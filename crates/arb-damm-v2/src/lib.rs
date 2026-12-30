#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Meteora DAMM v2 (`cp-amm`) adapter.
//!
//! Design invariants (docs/06, AGENTS.md):
//! - Quote math is a local port of `MeteoraAg/damm-v2` `programs/cp-amm/src`,
//!   including every rounding direction: trading fee ceil, protocol split
//!   floor, concentrated-range sqrt-price ceil/floor, output floors, and the
//!   ceiling-scaled dynamic fee. See [`fees`] and [`swap_math`] for the
//!   source mapping. No unique upstream commit pin is recorded: Pool
//!   `INIT_SPACE` 1104 matches both release 0.2.5 (`5398b5c`) and 0.2.6
//!   (`ebaab5e`). RateLimiter quoting follows 0.2.6 (deployed on mainnet
//!   2026-12-23 per Meteora's changelog): the mode is deprecated and removed
//!   from the program, and existing pools charge the cliff numerator flat.
//!   Do not treat a guessed SHA as a pin.
//! - This adapter is pure: it reads only from the supplied [`SnapshotView`]
//!   and never opens an RPC/WebSocket connection.
//! - Missing, stale, or unsupported state is rejected explicitly.
//! - Token-2022 transfer fees are honored from mint bytes (same
//!   `spl-token-2022` `TransferFeeConfig::calculate_fee` the program calls);
//!   transfer hooks and non-transferable mints are rejected.
//! - Quotes fill `execution_price_x64` and `price_impact_bps` so scanner and
//!   RiskGate admission use the same measured impact as the other DEX adapters.
//! - Swap instructions are built exclusively from state that was quoted; a
//!   digest drift between quote-time and build-time state is a hard error.

mod fees;
mod state;
mod swap_math;
mod u256;

pub use fees::{FeeParams, MAX_FEE_NUMERATOR_V0, MAX_FEE_NUMERATOR_V1};
pub use state::{decode_pool, PoolState, POOL_ACCOUNT_LEN, POOL_DISCRIMINATOR};
pub use swap_math::{swap_compounding, swap_concentrated, ConcentratedSwapOutput};

use arb_errors::{ArbError, ArbResult, DecodeError, RiskRejection};
use arb_protocol_interface::{
    spl_mint_decimals, AnalyticCurveProfile, AnalyticCurveSegment, BoundaryFill, DepthBoundary,
    DexAdapter, DiscoveredKeys, MintIdentity, PoolDepth, PoolMechanism, ProtocolQuote,
};
use arb_types::{now_unix_ns, AccountSnapshot, QuoteProvenance, SnapshotView, SwapForY, TokenPair};
use solana_instruction::{AccountMeta, Instruction};
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use spl_token_2022::extension::{
    transfer_fee::{TransferFee, TransferFeeConfig},
    transfer_hook::TransferHook,
    BaseStateWithExtensions, ExtensionType, StateWithExtensions,
};
use spl_token_2022::state::{Account as TokenAccountState, AccountState, Mint};

/// Meteora DAMM v2 (`cp-amm`) mainnet program id (`declare_id!` of the
/// program crate).
pub const DAMM_V2_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG");

/// `sha256("global:swap2")[:8]` — anchor discriminator of the `swap2`
/// instruction (`SwapCtx` + `SwapParameters2 { amount_0, amount_1, swap_mode }`).
/// Cross-checked against the cp-amm IDL mirrored at
/// `Solana-DeFi-Knowledge/04-REFERENCES/meteora-damm-v2-idl.json`
/// (`swap2.discriminator == [65, 75, 63, 76, 235, 91, 91, 136]`, and the
/// `SwapParameters2` fields `amount_0: u64`, `amount_1: u64`, `swap_mode: u8`).
const SWAP2_DISCRIMINATOR: [u8; 8] = [65, 75, 63, 76, 235, 91, 91, 136];

/// `SwapMode::ExactIn` as the `swap_mode: u8` wire byte (the IDL declares
/// the field as a bare `u8` without enumerating variants; 0 = ExactIn).
const SWAP_MODE_EXACT_IN: u8 = 0;

/// `constants::seeds::POOL_AUTHORITY_PREFIX`.
const POOL_AUTHORITY_SEED: &[u8] = b"pool_authority";
/// Pool-side token vault PDA seeds: `[token_vault, token_mint, pool]`.
const TOKEN_VAULT_SEED: &[u8] = b"token_vault";

/// `const_pda::EVENT_AUTHORITY_SEEDS` (`#[event_cpi]` authority PDA).
const EVENT_AUTHORITY_SEED: &[u8] = b"__event_authority";

/// The `swap2` instruction's fixed account count: 12 `SwapCtx` accounts (with
/// the referral account set to `program_id` when absent) plus the `#[event_cpi]`
/// authority and program accounts. Per the cp-amm IDL above, `swap2` uses the
/// same `SwapCtx` fixed list, in the same order, as the legacy `swap` — so the
/// account order is unchanged by the migration (no remaining accounts are
/// appended; cp-amm 0.2.6 also dropped the RateLimiter sysvar account).
pub const SWAP_INSTRUCTION_ACCOUNTS: usize = 14;

/// `2^64` scaling of DAMM v2's Q64.64 sqrt-price representation.
const ONE_Q64: u128 = 1u128 << 64;

/// Upper bound for the advisory [`PoolDepth`] step: at 100% the price-step
/// factor is exactly 2, which keeps every depth product inside its target
/// width.
const MAX_DEPTH_STEP_BPS: u16 = 10_000;

/// Adapter for the Meteora DAMM v2 program. [`DexAdapter`] implementation.
#[derive(Debug, Clone)]
pub struct DammV2Adapter {
    program_id: Pubkey,
    /// `find_program_address([b"pool_authority"], program_id)` — vault
    /// authority for pool-to-user transfers.
    pool_authority: Pubkey,
    /// `find_program_address([b"__event_authority"], program_id)`.
    event_authority: Pubkey,
    /// Max slot spread accepted inside a snapshot view before quoting.
    max_slot_skew: u64,
    /// Advisory price-step granularity (bps) used by [`PoolDepth`] sizing.
    depth_step_bps: u16,
}

/// Mint-side transfer context decoded from mint bytes.
#[derive(Debug, Clone)]
struct MintInfo {
    /// Active epoch transfer fee, when the mint carries the extension.
    transfer_fee: Option<TransferFee>,
}

impl DammV2Adapter {
    /// Mainnet DAMM v2 (cp-amm) program id used by default.
    pub const DEFAULT_PROGRAM_ID: Pubkey = DAMM_V2_PROGRAM_ID;

    /// Creates an adapter for `program_id`, rejecting a zero or over-100%
    /// `depth_step_bps` and deriving the pool/event authority PDAs.
    pub fn new(program_id: Pubkey, max_slot_skew: u64, depth_step_bps: u16) -> ArbResult<Self> {
        if depth_step_bps == 0 || depth_step_bps > MAX_DEPTH_STEP_BPS {
            return Err(ArbError::Protocol(
                "damm v2 depth_step_bps must be in 1..=10000".into(),
            ));
        }
        let (pool_authority, _) = Pubkey::find_program_address(&[POOL_AUTHORITY_SEED], &program_id);
        let (event_authority, _) =
            Pubkey::find_program_address(&[EVENT_AUTHORITY_SEED], &program_id);
        Ok(Self {
            program_id,
            pool_authority,
            event_authority,
            max_slot_skew,
            depth_step_bps,
        })
    }

    /// Default mainnet adapter.
    pub fn mainnet(max_slot_skew: u64) -> ArbResult<Self> {
        Self::new(Self::DEFAULT_PROGRAM_ID, max_slot_skew, 25)
    }

    /// Decode and validate a raw `Pool` account snapshot.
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

    /// Load the pool and its mints, enforcing activation/status policy:
    /// disabled pools and pre-activation pools (swappable only by the
    /// whitelisted vault, which this bot is not) are rejected.
    fn load_quote_context(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> ArbResult<(PoolState, MintInfo, MintInfo, bool, u64)> {
        view.coherent(self.max_slot_skew)?;

        let pool_state = self.decode_pool_snapshot(view.require(pool)?)?;
        if pool_state.pool_status != state::POOL_STATUS_ENABLE {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool} is disabled (status {})",
                pool_state.pool_status
            ))));
        }
        let current_point = self.current_point(&pool_state, view)?;
        if current_point < pool_state.activation_point {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool} is not active yet (point {current_point} < activation {}); \
                 pre-activation swaps are restricted to the whitelisted vault",
                pool_state.activation_point
            ))));
        }

        let a_to_b = swap_for_y.0;
        let (mint_in, mint_out) = if a_to_b {
            (pool_state.token_a_mint, pool_state.token_b_mint)
        } else {
            (pool_state.token_b_mint, pool_state.token_a_mint)
        };
        let mint_in = self.load_mint(mint_in, view)?;
        let mint_out = self.load_mint(mint_out, view)?;

        let expected_vault_a = Pubkey::find_program_address(
            &[
                TOKEN_VAULT_SEED,
                pool_state.token_a_mint.as_ref(),
                pool.as_ref(),
            ],
            &self.program_id,
        )
        .0;
        let expected_vault_b = Pubkey::find_program_address(
            &[
                TOKEN_VAULT_SEED,
                pool_state.token_b_mint.as_ref(),
                pool.as_ref(),
            ],
            &self.program_id,
        )
        .0;
        if pool_state.token_a_vault != expected_vault_a
            || pool_state.token_b_vault != expected_vault_b
        {
            return Err(ArbError::Protocol(format!(
                "pool {pool}: DAMM v2 vault PDA mismatch (A expected {expected_vault_a}, got {}; B expected {expected_vault_b}, got {})",
                pool_state.token_a_vault, pool_state.token_b_vault
            )));
        }

        let token_a_program = view.require(&pool_state.token_a_mint)?.owner;
        let token_b_program = view.require(&pool_state.token_b_mint)?.owner;
        self.validate_pool_vault(
            view.require(&pool_state.token_a_vault)?,
            &token_a_program,
            &pool_state.token_a_mint,
            "token_a_vault",
        )?;
        self.validate_pool_vault(
            view.require(&pool_state.token_b_vault)?,
            &token_b_program,
            &pool_state.token_b_mint,
            "token_b_vault",
        )?;

        Ok((pool_state, mint_in, mint_out, a_to_b, current_point))
    }

    /// `ActivationHandler::get_current_point`: slot or unix timestamp
    /// depending on the pool's activation type. Values come from the
    /// snapshot view's clock, never from a live RPC call.
    fn current_point(&self, pool: &PoolState, view: &SnapshotView) -> ArbResult<u64> {
        match pool.activation_type {
            state::ACTIVATION_TYPE_SLOT => Ok(view.clock.slot.0),
            state::ACTIVATION_TYPE_TIMESTAMP => u64::try_from(view.clock.unix_timestamp)
                .map_err(|_| ArbError::Protocol("snapshot clock timestamp is negative".into())),
            other => Err(ArbError::Decode(DecodeError::Malformed {
                field: "activation_type",
                reason: format!("unknown value {other}"),
            })),
        }
    }

    /// Decode a mint snapshot: owner must be SPL Token or Token-2022,
    /// transfer hooks / non-transferable mints are rejected, Token-2022
    /// wrapped SOL is rejected (its synthetic semantics break atomic loops).
    fn load_mint(&self, mint: Pubkey, view: &SnapshotView) -> ArbResult<MintInfo> {
        let snap = view.require(&mint)?;
        let token_program = snap.owner;
        if token_program != spl_token::ID && token_program != spl_token_2022::ID {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "mint {mint} is owned by unsupported token program {token_program}"
            ))));
        }
        if token_program == spl_token_2022::ID && mint == spl_token_2022::native_mint::ID {
            return Err(ArbError::Risk(RiskRejection::PoolState(
                "Token-2022 wrapped SOL is rejected by DAMM v2 pools; refusing to quote".into(),
            )));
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
        if token_program == spl_token::ID {
            return Ok(MintInfo { transfer_fee: None });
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
                | ExtensionType::DefaultAccountState
                | ExtensionType::Pausable => {}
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
                ExtensionType::NonTransferable => {
                    return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                        "mint {mint} is non-transferable; cannot be swapped"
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
                    "mint {mint} has an active transfer-hook extension; hooks are not supported"
                ))));
            }
        }
        if extension_types.contains(&ExtensionType::DefaultAccountState) {
            let default_state = unpacked
                .get_extension::<spl_token_2022::extension::default_account_state::DefaultAccountState>()
                .map_err(|error| {
                    ArbError::Decode(DecodeError::Malformed {
                        field: "mint_default_account_state",
                        reason: format!("{mint}: {error}"),
                    })
                })?;
            if default_state.state != spl_token_2022::state::AccountState::Initialized as u8 {
                return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                    "mint {mint} creates frozen or otherwise non-initialized Token-2022 accounts; the swap composer cannot thaw the ATA"
                ))));
            }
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
        Ok(MintInfo { transfer_fee })
    }

    /// Validate both pool-side vault accounts against the mint token program,
    /// mint key and global DAMM pool authority before trusting pool balances.
    fn validate_pool_vault(
        &self,
        snap: &AccountSnapshot,
        expected_token_program: &Pubkey,
        expected_mint: &Pubkey,
        label: &'static str,
    ) -> ArbResult<()> {
        if snap.owner != *expected_token_program {
            return Err(DecodeError::Owner {
                expected: expected_token_program.to_string(),
                actual: snap.owner.to_string(),
            }
            .into());
        }
        let base = if snap.data.len() == TokenAccountState::LEN {
            TokenAccountState::unpack(&snap.data).map_err(|e| {
                ArbError::Decode(DecodeError::Malformed {
                    field: "pool_vault",
                    reason: format!("{label} {}: {e}", snap.pubkey),
                })
            })?
        } else {
            StateWithExtensions::<TokenAccountState>::unpack(&snap.data)
                .map_err(|e| {
                    ArbError::Decode(DecodeError::Malformed {
                        field: "pool_vault",
                        reason: format!("{label} {}: {e}", snap.pubkey),
                    })
                })?
                .base
        };
        if base.mint != *expected_mint {
            return Err(ArbError::Protocol(format!(
                "{label} {} mint mismatch: expected {expected_mint}, got {}",
                snap.pubkey, base.mint
            )));
        }
        if base.owner != self.pool_authority {
            return Err(ArbError::Protocol(format!(
                "{label} {} authority mismatch: expected pool authority {}, got {}",
                snap.pubkey, self.pool_authority, base.owner
            )));
        }
        if base.state != AccountState::Initialized {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "{label} {} is not an initialized, unfrozen token account",
                snap.pubkey
            ))));
        }
        Ok(())
    }

    /// Apply the mint's epoch transfer fee exactly like the program's
    /// `calculate_transfer_fee_excluded_amount`.
    fn transfer_fee_excluded(mint: &MintInfo, amount: u64) -> ArbResult<u64> {
        match mint.transfer_fee {
            Some(fee) => {
                let charged = fee.calculate_fee(amount).ok_or(ArbError::Protocol(
                    "transfer fee calculation overflowed".into(),
                ))?;
                amount.checked_sub(charged).ok_or(ArbError::Protocol(
                    "transfer fee exceeds the input amount".into(),
                ))
            }
            None => Ok(amount),
        }
    }

    /// Every account that must be present in the view to quote and build a
    /// swap on `pool`: the pool itself (carries all fee parameters), both
    /// mints (token programs + transfer fees) and both vaults (instruction
    /// accounts, presence guards staleness of the tracked token amounts).
    fn required_account_list(pool: &Pubkey, state: &PoolState) -> Vec<Pubkey> {
        vec![
            *pool,
            state.token_a_mint,
            state.token_b_mint,
            state.token_a_vault,
            state.token_b_vault,
        ]
    }

    /// Curve output for a transfer-fee-excluded input, per collect-fee mode.
    fn curve_output(&self, state: &PoolState, amount_in_net: u64, a_to_b: bool) -> ArbResult<u64> {
        if state.collect_fee_mode == state::COLLECT_FEE_MODE_COMPOUNDING {
            if state.layout_version != state::LAYOUT_VERSION_TRACKED_AMOUNTS {
                return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                    "compounding pool does not track token amounts (layout version {})",
                    state.layout_version
                ))));
            }
            swap_math::swap_compounding(
                state.token_a_amount,
                state.token_b_amount,
                amount_in_net,
                a_to_b,
            )
        } else {
            swap_math::swap_concentrated(
                state.sqrt_price,
                state.liquidity,
                state.sqrt_min_price,
                state.sqrt_max_price,
                amount_in_net,
                a_to_b,
            )
            .map(|out| out.amount_out)
        }
    }

    fn quote_price_impact_bps(
        &self,
        state: &PoolState,
        curve_in: u64,
        a_to_b: bool,
    ) -> ArbResult<Option<i32>> {
        if state.collect_fee_mode == state::COLLECT_FEE_MODE_COMPOUNDING {
            let (in_reserve, out_reserve) = if a_to_b {
                (state.token_a_amount, state.token_b_amount)
            } else {
                (state.token_b_amount, state.token_a_amount)
            };
            let curve_out = swap_math::swap_compounding(
                state.token_a_amount,
                state.token_b_amount,
                curve_in,
                a_to_b,
            )?;
            let new_in = in_reserve.checked_add(curve_in).ok_or_else(|| {
                ArbError::Protocol("damm compounding input reserve overflow".into())
            })?;
            let new_out = out_reserve.checked_sub(curve_out).ok_or_else(|| {
                ArbError::Protocol("damm compounding output reserve underflow".into())
            })?;
            Ok(reserve_price_impact_bps(
                u128::from(in_reserve),
                u128::from(out_reserve),
                u128::from(new_in),
                u128::from(new_out),
            ))
        } else {
            let swapped = swap_math::swap_concentrated(
                state.sqrt_price,
                state.liquidity,
                state.sqrt_min_price,
                state.sqrt_max_price,
                curve_in,
                a_to_b,
            )?;
            Ok(concentrated_price_impact_bps(
                state.sqrt_price,
                swapped.next_sqrt_price,
                a_to_b,
            ))
        }
    }

    fn fees_on_input(pool: &PoolState, a_to_b: bool) -> ArbResult<bool> {
        match pool.collect_fee_mode {
            state::COLLECT_FEE_MODE_BOTH_TOKEN => Ok(false),
            // OnlyB: fee is on the input when paying in token B.
            state::COLLECT_FEE_MODE_ONLY_B => Ok(!a_to_b),
            // Compounding: fee is on the input when paying in token B.
            state::COLLECT_FEE_MODE_COMPOUNDING => Ok(!a_to_b),
            other => Err(ArbError::Decode(DecodeError::Malformed {
                field: "collect_fee_mode",
                reason: format!("unknown value {other}"),
            })),
        }
    }

    fn depth_from_state(&self, state: &PoolState, swap_for_y: SwapForY) -> PoolDepth {
        let a_to_b = swap_for_y.0;
        let empty = PoolDepth {
            absorbable_input: 0,
            marginal_rate: (0, 0),
            first_step_depth: 0,
            step_bps: self.depth_step_bps,
        };
        if state.pool_status != state::POOL_STATUS_ENABLE
            || self.depth_step_bps > MAX_DEPTH_STEP_BPS
        {
            return empty;
        }
        let step = u128::from(self.depth_step_bps);
        // Q64.64 floor of sqrt(1 + step_bps/10_000); with the validated
        // `step_bps <= 10_000` bound the fraction is <= 2, so
        // `u = sqrt1p - 2^64` stays below 2^63 and every product below
        // fits its target width.
        let sqrt1p = match fees::sqrt_ratio_q64(10_000 + step, 10_000) {
            Some(v) if v > ONE_Q64 => v - ONE_Q64,
            _ => return empty,
        };
        let u = sqrt1p;
        if u == 0 {
            return empty;
        }
        if state.collect_fee_mode == state::COLLECT_FEE_MODE_COMPOUNDING {
            let (in_reserve, out_reserve) = if a_to_b {
                (state.token_a_amount, state.token_b_amount)
            } else {
                (state.token_b_amount, state.token_a_amount)
            };
            if in_reserve == 0 || out_reserve == 0 {
                return empty;
            }
            // Continuous constant-product curve: the whole input reserve is
            // walkable and the marginal rate is the reserve ratio. The
            // first-step depth solves `(r/(r+d))^2 = 1/(1+step)` for the
            // input `d`, i.e. `d = r*(sqrt(1+step)-1)`.
            let Some(first_step_depth) = u256::mul_u128(u128::from(in_reserve), u)
                .shr64_to_u128()
                .and_then(|v| u64::try_from(v).ok())
            else {
                return empty;
            };
            PoolDepth {
                absorbable_input: u128::from(in_reserve),
                marginal_rate: (u128::from(out_reserve), u128::from(in_reserve)),
                first_step_depth,
                step_bps: self.depth_step_bps,
            }
        } else {
            if state.liquidity == 0 || state.sqrt_price == 0 {
                return empty;
            }
            let Some(absorbable_input) = swap_math::max_absorbable_input_concentrated(
                state.sqrt_price,
                state.liquidity,
                state.sqrt_min_price,
                state.sqrt_max_price,
                a_to_b,
            )
            .map(u128::from) else {
                return empty;
            };
            // Marginal rates at the active price point. Let
            // `price = sqrt_price^2 = P * 2^128`, where `P` is the spot price of
            // token A denominated in token B (`P_A_in_B`). Then:
            //   A to B (B out per A in): rate = P     = price / 2^128
            //   B to A (A out per B in): rate = 1 / P = 2^128 / price
            // Both are emitted as an exact `num / den` u128 fraction. A rate is
            // reported as unknown `(0, 0)` only when it is not representable in
            // the chosen scale (overflow beyond u128, or a sub-2^-64 underflow).
            let price = u256::mul_u128(state.sqrt_price, state.sqrt_price);
            let marginal_rate = if a_to_b {
                // rate = P = (price >> 64) / 2^64 when `price >> 64` fits u128
                // (i.e. P < 2^64); otherwise fall back to floor(P) / 1.
                match price.shr64_to_u128() {
                    Some(v) if v != 0 => (v, ONE_Q64),
                    _ => {
                        let hi = price.high_half();
                        if hi == 0 {
                            (0, 0)
                        } else {
                            (hi, 1)
                        }
                    }
                }
            } else if price.high_half() == 0 {
                // P < 1: rate = 2^128 / price (>= 1), floored to a unit
                // denominator. `price` fits u128 in this branch.
                match u256::U256::shifted_up(1).div_rem(u256::U256::from_u128(price.lo)) {
                    Some((q, _)) => match q.to_u128_checked() {
                        Some(v) if v != 0 => (v, 1),
                        _ => (0, 0),
                    },
                    None => (0, 0),
                }
            } else {
                // P >= 1: rate = 1/P in Q64.64 = floor(2^192 / price) / 2^64.
                let two_pow_192 = u256::U256 {
                    lo: 0,
                    hi: 1u128 << 64,
                };
                match two_pow_192.div_rem(price) {
                    Some((q, _)) => match q.to_u128_checked() {
                        Some(v) if v != 0 => (v, ONE_Q64),
                        _ => (0, 0),
                    },
                    None => (0, 0),
                }
            };
            // First-step depth: the input that moves the marginal price by
            // one `step_bps` step against the swapper.
            //   A to B: `d = floor(floor(L*u / 2^64) / sqrt_price)`
            //   B to A: `d = floor((L*sqrt_price) >> 128 * u / 2^64)`
            let Some(first_step_depth) = (if a_to_b {
                u256::mul_u128(state.liquidity, u)
                    .shr64_to_u128()
                    .map(|v| v / state.sqrt_price)
            } else {
                let product = u256::mul_u128(state.liquidity, state.sqrt_price);
                u256::mul_u128(product.high_half(), u).shr64_to_u128()
            })
            .and_then(|v| u64::try_from(v).ok()) else {
                return empty;
            };
            PoolDepth {
                absorbable_input,
                marginal_rate,
                first_step_depth,
                step_bps: self.depth_step_bps,
            }
        }
    }
}

fn damm_gcd(a: u128, b: u128) -> u128 {
    if b == 0 {
        a
    } else {
        damm_gcd(b, a % b)
    }
}

fn reduce_ratio(mut numerator: u128, mut denominator: u128) -> Option<(u128, u128)> {
    if numerator == 0 || denominator == 0 {
        return None;
    }
    let divisor = damm_gcd(numerator, denominator);
    numerator /= divisor;
    denominator /= divisor;
    Some((numerator, denominator))
}

fn reduce_product_ratio(mut a: u128, mut b: u128, mut denominator: u128) -> Option<(u128, u128)> {
    if a == 0 || b == 0 || denominator == 0 {
        return None;
    }
    let first = damm_gcd(a, denominator);
    a /= first;
    denominator /= first;
    let second = damm_gcd(b, denominator);
    b /= second;
    denominator /= second;
    reduce_ratio(a.checked_mul(b)?, denominator)
}

/// Multiply a rational by factor_num/factor_den with cross-cancellation
/// before multiplication. This keeps the analytical profile within u128.
fn reduce_scaled_ratio(
    numerator: u128,
    denominator: u128,
    factor_num: u128,
    factor_den: u128,
) -> Option<(u128, u128)> {
    if numerator == 0 || denominator == 0 || factor_num == 0 || factor_den == 0 {
        return None;
    }
    let first = damm_gcd(numerator, factor_den);
    let numerator = numerator / first;
    let factor_den = factor_den / first;
    let second = damm_gcd(factor_num, denominator);
    let factor_num = factor_num / second;
    let denominator = denominator / second;
    reduce_ratio(
        numerator.checked_mul(factor_num)?,
        denominator.checked_mul(factor_den)?,
    )
}

impl DexAdapter for DammV2Adapter {
    fn analytic_curve_profile(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<AnalyticCurveProfile> {
        let (state, mint_in, mint_out, a_to_b, current_point) =
            self.load_quote_context(pool, view, swap_for_y).ok()?;
        if state.fees.dynamic.initialized
            || !matches!(
                state.fees.base_fee_mode,
                fees::BASE_FEE_MODE_TIME_LINEAR | fees::BASE_FEE_MODE_TIME_EXPONENTIAL
            )
            || mint_in.transfer_fee.is_some()
            || mint_out.transfer_fee.is_some()
        {
            return None;
        }

        let fee_den = fees::FEE_DENOMINATOR;
        let fee_num = u128::from(
            state
                .fees
                .total_trading_fee_numerator(current_point, state.sqrt_price)
                .ok()?,
        );
        let fee_keep = fee_den.checked_sub(fee_num)?;
        if fee_keep == 0 {
            return None;
        }

        let fee_on_input = Self::fees_on_input(&state, a_to_b).ok()?;
        if state.collect_fee_mode == state::COLLECT_FEE_MODE_COMPOUNDING {
            if state.layout_version != state::LAYOUT_VERSION_TRACKED_AMOUNTS {
                return None;
            }
            let reserve_in = if a_to_b {
                state.token_a_amount
            } else {
                state.token_b_amount
            };
            let reserve_out = if a_to_b {
                state.token_b_amount
            } else {
                state.token_a_amount
            };
            if reserve_in == 0 || reserve_out == 0 {
                return None;
            }
            let (virtual_num, virtual_den) = if fee_on_input {
                reduce_scaled_ratio(u128::from(reserve_in), 1, fee_den, fee_keep)?
            } else {
                (u128::from(reserve_in), 1)
            };
            return Some(AnalyticCurveProfile {
                segments: vec![AnalyticCurveSegment {
                    fee_rate: None,
                    volatility_fee_state: None,
                    input_start: 0,
                    output_start: 0,
                    input_capacity: u128::MAX,
                    marginal_rate_num: u128::from(reserve_out).checked_mul(fee_keep)?,
                    marginal_rate_den: u128::from(reserve_in).checked_mul(fee_den)?,
                    virtual_input_reserve_num: virtual_num,
                    virtual_input_reserve_den: virtual_den,
                }],
                monotone_concave: true,
                complete: true,
            });
        }

        // DAMM v2 non-compounding pools have one bounded concentrated range.
        // Its exact curve is the same rational form as a CLMM tick interval,
        // but the final price bound is sqrt_min/sqrt_max rather than a tick.
        if !matches!(
            state.collect_fee_mode,
            state::COLLECT_FEE_MODE_BOTH_TOKEN | state::COLLECT_FEE_MODE_ONLY_B
        ) || state.sqrt_price == 0
            || state.liquidity == 0
        {
            return None;
        }
        let q64 = 1u128.checked_shl(64)?;
        let (sqrt_num, sqrt_den) = reduce_ratio(state.sqrt_price, q64)?;
        let (spot_num, spot_den) = if a_to_b {
            (
                sqrt_num.checked_mul(sqrt_num)?,
                sqrt_den.checked_mul(sqrt_den)?,
            )
        } else {
            (
                sqrt_den.checked_mul(sqrt_den)?,
                sqrt_num.checked_mul(sqrt_num)?,
            )
        };
        let (marginal_rate_num, marginal_rate_den) =
            reduce_scaled_ratio(spot_num, spot_den, fee_keep, fee_den)?;

        // Virtual input reserve:
        // A->B: L / sqrt(P) = L*Q64 / sqrt_price_x64.
        // B->A: L * sqrt(P) = L*sqrt_price_x64 / Q64.
        let (virtual_num, virtual_den) = if a_to_b {
            reduce_product_ratio(state.liquidity, q64, state.sqrt_price)?
        } else {
            reduce_product_ratio(state.liquidity, state.sqrt_price, q64)?
        };
        let (virtual_input_reserve_num, virtual_input_reserve_den) = if fee_on_input {
            reduce_scaled_ratio(virtual_num, virtual_den, fee_den, fee_keep)?
        } else {
            (virtual_num, virtual_den)
        };

        let net_capacity = swap_math::max_absorbable_input_concentrated(
            state.sqrt_price,
            state.liquidity,
            state.sqrt_min_price,
            state.sqrt_max_price,
            a_to_b,
        )?;
        if net_capacity == 0 {
            return None;
        }
        // Reuse the adapter's exact bounded-range swap math at the analytic
        // range endpoint to capture its floor/ceil conventions.
        let endpoint = swap_math::swap_concentrated(
            state.sqrt_price,
            state.liquidity,
            state.sqrt_min_price,
            state.sqrt_max_price,
            net_capacity,
            a_to_b,
        )
        .ok()?;
        if endpoint.amount_out == 0 {
            return None;
        }
        let input_capacity = if fee_on_input {
            arb_math::mul_div_ceil(u128::from(net_capacity), fee_den, fee_keep).ok()?
        } else {
            u128::from(net_capacity)
        };
        let output_net = if fee_on_input {
            u128::from(endpoint.amount_out)
        } else {
            u128::from(
                fees::fee_on_amount(endpoint.amount_out, u64::try_from(fee_num).ok()?)
                    .ok()?
                    .0,
            )
        };
        if input_capacity == 0 || output_net == 0 {
            return None;
        }

        Some(AnalyticCurveProfile {
            segments: vec![AnalyticCurveSegment {
                fee_rate: None,
                volatility_fee_state: None,
                input_start: 0,
                output_start: 0,
                input_capacity,
                marginal_rate_num,
                marginal_rate_den,
                virtual_input_reserve_num,
                virtual_input_reserve_den,
            }],
            monotone_concave: true,
            complete: true,
        })
    }

    fn mechanism(&self, pool: &Pubkey, view: &SnapshotView) -> PoolMechanism {
        // The mechanism is a property of the decoded pool state, not a blanket
        // assumption: compounding pools run a constant-product curve on their
        // tracked reserves, every other collect-fee mode runs the concentrated
        // (single-range) liquidity curve. Mislabelling a concentrated pool as
        // constant-product would let the optimizer apply a CPMM closed form to
        // it, so the classification is derived from `collect_fee_mode`.
        match view.require(pool) {
            Ok(snap) => match self.decode_pool_snapshot(snap) {
                Ok(state) if state.collect_fee_mode == state::COLLECT_FEE_MODE_COMPOUNDING => {
                    PoolMechanism::ConstantProduct
                }
                Ok(_) => PoolMechanism::ConcentratedRange,
                Err(_) => PoolMechanism::Unknown,
            },
            Err(_) => PoolMechanism::Unknown,
        }
    }

    fn program_id(&self) -> Pubkey {
        self.program_id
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
        let _checked = self.load_mint(*mint, view)?;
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

        let (state, mint_in, mint_out, a_to_b, current_point) =
            self.load_quote_context(pool, view, swap_for_y)?;

        let net_in = Self::transfer_fee_excluded(&mint_in, amount_in)?;
        if net_in == 0 {
            return Err(ArbError::Risk(RiskRejection::PoolState(
                "input fully consumed by the mint's transfer fee".into(),
            )));
        }

        // Quote the current swap from the accumulator already stored in
        // this snapshot. update_pre_swap advances the reference for the next
        // state transition; applying it here would charge this swap using a
        // post-update volatility reference and diverge from on-chain order.
        let total_numerator = state
            .fees
            .total_trading_fee_numerator(current_point, state.sqrt_price)?;
        let fees_on_input = Self::fees_on_input(&state, a_to_b)?;
        let (input_mint, output_mint) = if a_to_b {
            (state.token_a_mint, state.token_b_mint)
        } else {
            (state.token_b_mint, state.token_a_mint)
        };
        let fee_mint = if fees_on_input {
            input_mint
        } else {
            output_mint
        };

        let (lp_net_out, trading_fee, curve_in) = if fees_on_input {
            let (net_after_fee, fee) = fees::fee_on_amount(net_in, total_numerator)?;
            let out = self.curve_output(&state, net_after_fee, a_to_b)?;
            (out, fee, net_after_fee)
        } else {
            let pre_fee_out = self.curve_output(&state, net_in, a_to_b)?;
            let (out, fee) = fees::fee_on_amount(pre_fee_out, total_numerator)?;
            (out, fee, net_in)
        };
        let (lp_fee, protocol_fee) =
            fees::split_lp_and_protocol(trading_fee, state.fees.protocol_fee_percent)?;

        let amount_out = Self::transfer_fee_excluded(&mint_out, lp_net_out)?;
        if amount_out == 0 {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: swap rounds to zero output"
            ))));
        }
        let input_transfer_fee = amount_in
            .checked_sub(net_in)
            .ok_or_else(|| ArbError::Protocol("input transfer fee underflow".into()))?;
        let output_transfer_fee = lp_net_out
            .checked_sub(amount_out)
            .ok_or_else(|| ArbError::Protocol("output transfer fee underflow".into()))?;
        let execution_price_x64 =
            arb_math::mul_div_floor(u128::from(amount_out), 1u128 << 64, u128::from(amount_in))
                .ok();
        let price_impact_bps = self.quote_price_impact_bps(&state, curve_in, a_to_b)?;
        if price_impact_bps.is_none() || execution_price_x64.is_none() {
            return Err(ArbError::Risk(RiskRejection::PoolState(format!(
                "pool {pool}: DAMM quote could not measure execution price or impact"
            ))));
        }

        let marginal_depth = self.depth_from_state(&state, swap_for_y);
        let spot_price_x64 = arb_math::price_x64_from_ratio(
            marginal_depth.marginal_rate.0,
            marginal_depth.marginal_rate.1,
        );

        let required_accounts = Self::required_account_list(pool, &state);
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
            // cp-amm `PoolFeesStruct` splits claiming, compounding, protocol,
            // and referral shares. There is no creator-fee bucket, so zero is
            // a known absence.
            creator_fee: 0,
            creator_fee_mint: fee_mint,
            creator_fee_on_output: false,
            input_transfer_fee,
            output_transfer_fee,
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
        Some(self.depth_from_state(&state, swap_for_y))
    }

    fn depth_boundaries(
        &self,
        pool: &Pubkey,
        view: &SnapshotView,
        swap_for_y: SwapForY,
    ) -> Option<Vec<DepthBoundary>> {
        // A concentrated DAMM pool has one finite sqrt-price range. CP mode
        // is a continuous asymptotic curve and deliberately exposes no hard
        // reserve boundary.
        if self.mechanism(pool, view) != PoolMechanism::ConcentratedRange {
            return None;
        }
        let depth = self.depth_profile(pool, view, swap_for_y)?;
        let input = u64::try_from(depth.absorbable_input).ok()?;
        let (rate_num, rate_den) = depth.rate()?;
        if input == 0 {
            return None;
        }
        let quote = self.quote_exact_in(pool, view, input, swap_for_y).ok()?;
        if quote.consumed_input != input || quote.amount_out == 0 {
            return None;
        }
        Some(vec![DepthBoundary {
            cumulative_input: u128::from(input),
            segment_input: u128::from(input),
            segment_output: u128::from(quote.amount_out),
            marginal_rate: (rate_num, rate_den),
        }])
    }

    /// Concentrated mode has one finite range edge. Compounding mode is a
    /// full-range constant product and has no interior breakpoint. A value
    /// that saturated at `u64::MAX` is an overflow sentinel, not a measured
    /// range edge, so it is not reported.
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
        match self.mechanism(pool, view) {
            PoolMechanism::ConstantProduct => BoundaryFill::default(),
            PoolMechanism::ConcentratedRange => {
                let Some(depth) = self.depth_profile(pool, view, swap_for_y) else {
                    return BoundaryFill::unsupported_only();
                };
                if depth.absorbable_input == 0 || depth.absorbable_input >= u128::from(u64::MAX) {
                    return BoundaryFill::unsupported_only();
                }
                if out.is_empty() {
                    return BoundaryFill {
                        written: 0,
                        truncated: true,
                        unsupported: false,
                    };
                }
                out[0] = depth.absorbable_input;
                BoundaryFill {
                    written: 1,
                    truncated: false,
                    unsupported: false,
                }
            }
            _ => BoundaryFill::unsupported_only(),
        }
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
            .map(|key| view.require(key).map(|s| (s.pubkey, s.data_digest())))
            .collect::<Result<Vec<_>, _>>()?;
        current_digests.sort_unstable();
        if current_digests != quote.provenance.account_digests {
            return Err(ArbError::Protocol(
                "quote provenance drifted from current snapshot state; re-quote required".into(),
            ));
        }

        let state = self.decode_pool_snapshot(view.require(pool)?)?;
        // RateLimiter pools build like any other pool: cp-amm 0.2.6 removed
        // the limiter, so `swap2` needs no instructions sysvar and imposes
        // no single-swap-per-pool constraint (see `fees::base_fee_numerator`).
        if !quote.required_accounts.iter().any(|key| key == pool) {
            return Err(ArbError::Protocol(
                "quote was not produced for this pool".into(),
            ));
        }
        let token_a_program = view.require(&state.token_a_mint)?.owner;
        let token_b_program = view.require(&state.token_b_mint)?.owner;

        let accounts = vec![
            AccountMeta::new_readonly(self.pool_authority, false),
            AccountMeta::new(*pool, false),
            AccountMeta::new(*user_token_in, false),
            AccountMeta::new(*user_token_out, false),
            AccountMeta::new(state.token_a_vault, false),
            AccountMeta::new(state.token_b_vault, false),
            AccountMeta::new_readonly(state.token_a_mint, false),
            AccountMeta::new_readonly(state.token_b_mint, false),
            AccountMeta::new(*user, true),
            AccountMeta::new_readonly(token_a_program, false),
            AccountMeta::new_readonly(token_b_program, false),
            AccountMeta::new_readonly(self.program_id, false),
            AccountMeta::new_readonly(self.event_authority, false),
            AccountMeta::new_readonly(self.program_id, false),
        ];
        debug_assert_eq!(accounts.len(), SWAP_INSTRUCTION_ACCOUNTS);

        // `swap2` data (25 bytes): discriminator || amount_0 (amount_in,
        // ExactIn) || amount_1 (minimum_amount_out) || swap_mode (ExactIn).
        let mut data = Vec::with_capacity(8 + 16 + 1);
        data.extend_from_slice(&SWAP2_DISCRIMINATOR);
        data.extend_from_slice(&amount_in.to_le_bytes());
        data.extend_from_slice(&min_amount_out.to_le_bytes());
        data.push(SWAP_MODE_EXACT_IN);

        Ok(Instruction {
            program_id: self.program_id,
            accounts,
            data,
        })
    }
}

fn impact_bps_from_u256(diff: u256::U256, denom: u256::U256) -> Option<i32> {
    if denom.is_zero() {
        return None;
    }
    let scaled = diff.checked_mul_u64(10_000)?;
    let half = denom.div_rem(u256::U256::from_u128(2))?.0;
    let rounded = scaled.checked_add(half)?;
    let bps = rounded.div_rem(denom)?.0.to_u128_checked()?;
    i32::try_from(bps).ok()
}

fn reserve_price_impact_bps(
    in_net: u128,
    out_net: u128,
    new_in: u128,
    new_out: u128,
) -> Option<i32> {
    if in_net == 0 || out_net == 0 || new_in == 0 || new_out == 0 {
        return None;
    }
    let before = u256::mul_u128(out_net, new_in);
    let after = u256::mul_u128(new_out, in_net);
    let (diff, denom) = if after >= before {
        (after.checked_sub(before)?, before)
    } else {
        (before.checked_sub(after)?, before)
    };
    impact_bps_from_u256(diff, denom)
}

fn concentrated_price_impact_bps(
    initial_sqrt_price: u128,
    terminal_sqrt_price: u128,
    a_to_b: bool,
) -> Option<i32> {
    if initial_sqrt_price == 0 || terminal_sqrt_price == 0 {
        return None;
    }
    let init_sq = u256::mul_u128(initial_sqrt_price, initial_sqrt_price);
    let term_sq = u256::mul_u128(terminal_sqrt_price, terminal_sqrt_price);
    let (diff, denom) = if a_to_b {
        if term_sq >= init_sq {
            (term_sq.checked_sub(init_sq)?, init_sq)
        } else {
            (init_sq.checked_sub(term_sq)?, init_sq)
        }
    } else if init_sq >= term_sq {
        (init_sq.checked_sub(term_sq)?, term_sq)
    } else {
        (term_sq.checked_sub(init_sq)?, term_sq)
    };
    impact_bps_from_u256(diff, denom)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_types::{ClockContext, ProviderId, Slot, UnixTimestampNs, WriteVersion};
    use spl_token_2022::extension::{
        BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut,
    };
    use std::collections::HashMap;
    use std::sync::Arc;

    fn token_2022_mint_with_hook(authority: Option<Pubkey>, program_id: Option<Pubkey>) -> Vec<u8> {
        let len = ExtensionType::try_calculate_account_len::<Mint>(&[ExtensionType::TransferHook])
            .expect("mint len");
        let mut data = vec![0u8; len];
        {
            let mut state = StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut data)
                .expect("uninitialized mint");
            state.base.is_initialized = true;
            state.base.decimals = 6;
            state.pack_base();
            state.init_account_type().expect("init account type");
            let hook = state
                .init_extension::<TransferHook>(true)
                .expect("init transfer hook");
            hook.authority = authority.try_into().expect("optional pubkey");
            hook.program_id = program_id.try_into().expect("optional pubkey");
        }
        data
    }

    fn token_2022_mint_with_permanent_delegate(delegate: Pubkey) -> Vec<u8> {
        use spl_token_2022::extension::permanent_delegate::PermanentDelegate;

        let len =
            ExtensionType::try_calculate_account_len::<Mint>(&[ExtensionType::PermanentDelegate])
                .expect("permanent-delegate mint len");
        let mut data = vec![0u8; len];
        {
            let mut state = StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut data)
                .expect("uninitialized mint");
            state.base.is_initialized = true;
            state.base.decimals = 6;
            state.pack_base();
            state.init_account_type().expect("init account type");
            let extension = state
                .init_extension::<PermanentDelegate>(true)
                .expect("init permanent delegate");
            extension.delegate = Some(delegate).try_into().expect("optional delegate");
        }
        data
    }

    fn token_2022_mint_with_unmodeled_extension(ext: ExtensionType) -> Vec<u8> {
        use spl_token_2022::extension::{
            pausable::PausableConfig, scaled_ui_amount::ScaledUiAmountConfig,
        };

        let len = ExtensionType::try_calculate_account_len::<Mint>(&[ext])
            .expect("unmodeled extension mint len");
        let mut data = vec![0u8; len];
        {
            let mut state = StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut data)
                .expect("uninitialized mint");
            state.base.is_initialized = true;
            state.base.decimals = 6;
            state.pack_base();
            state.init_account_type().expect("init account type");
            match ext {
                ExtensionType::Pausable => {
                    state
                        .init_extension::<PausableConfig>(true)
                        .expect("pausable");
                }
                ExtensionType::ScaledUiAmount => {
                    state
                        .init_extension::<ScaledUiAmountConfig>(true)
                        .expect("scaled UI amount");
                }
                _ => panic!("unexpected test extension: {ext:?}"),
            }
        }
        data
    }

    fn token_2022_mint_with_default_state(state_value: u8) -> Vec<u8> {
        use spl_token_2022::extension::default_account_state::DefaultAccountState;

        let len =
            ExtensionType::try_calculate_account_len::<Mint>(&[ExtensionType::DefaultAccountState])
                .expect("default-account-state mint len");
        let mut data = vec![0u8; len];
        {
            let mut state = StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut data)
                .expect("uninitialized mint");
            state.base.is_initialized = true;
            state.base.decimals = 6;
            state.pack_base();
            state.init_account_type().expect("init account type");
            let extension = state
                .init_extension::<DefaultAccountState>(true)
                .expect("init default account state");
            extension.state = state_value;
        }
        data
    }

    fn view_with_mint(mint: Pubkey, data: Vec<u8>) -> SnapshotView {
        let mut entries = HashMap::new();
        entries.insert(
            mint,
            AccountSnapshot {
                pubkey: mint,
                owner: spl_token_2022::ID,
                data: Arc::from(data),
                slot: Slot(100),
                write_version: WriteVersion(1),
                provider: ProviderId::new("test"),
                received_at_ns: UnixTimestampNs(0),
            },
        );
        SnapshotView::new(
            ClockContext {
                slot: Slot(100),
                epoch: 1,
                unix_timestamp: 1_700_000_000,
            },
            entries,
        )
    }

    #[test]
    fn load_mint_allows_revoked_transfer_hook_and_rejects_active_or_malformed() {
        let adapter = DammV2Adapter::mainnet(10).expect("adapter");
        let mint = Pubkey::new_unique();

        let revoked = token_2022_mint_with_hook(None, None);
        let view_revoked = view_with_mint(mint, revoked);
        assert!(adapter.load_mint(mint, &view_revoked).is_ok());

        let active = token_2022_mint_with_hook(None, Some(Pubkey::new_unique()));
        let view_active = view_with_mint(mint, active);
        assert!(adapter.load_mint(mint, &view_active).is_err());

        // Malformed TLV (valid base mint + AccountType::Mint + truncated TLV header)
        let mut malformed = vec![0u8; 82 + 83 + 1 + 2];
        Mint {
            is_initialized: true,
            decimals: 6,
            ..Mint::default()
        }
        .pack_into_slice(&mut malformed[..82]);
        malformed[165] = 1; // AccountType::Mint
        malformed[166] = 255; // invalid/truncated TLV
        let view_malformed = view_with_mint(mint, malformed);
        assert!(adapter.load_mint(mint, &view_malformed).is_err());
    }

    #[test]
    fn load_mint_accepts_pausable_unpaused_and_scaled_ui_extensions() {
        // Pausable(unpaused) and ScaledUiAmount are passive for raw-amount
        // quoting (mirrors DLMM/Raydium); a paused mint rejects in load_mint.
        let adapter = DammV2Adapter::mainnet(10).expect("adapter");
        let mint = Pubkey::new_unique();

        for extension in [ExtensionType::Pausable, ExtensionType::ScaledUiAmount] {
            let view = view_with_mint(mint, token_2022_mint_with_unmodeled_extension(extension));
            assert!(
                adapter.load_mint(mint, &view).is_ok(),
                "extension {extension:?} in live state must be accepted"
            );
        }
    }

    #[test]
    fn load_mint_rejects_permanent_delegate_confidential_transfer_and_frozen_default_accounts() {
        use spl_token_2022::extension::confidential_transfer::ConfidentialTransferMint;

        let adapter = DammV2Adapter::mainnet(10).expect("adapter");
        let mint = Pubkey::new_unique();

        let permanent_delegate = token_2022_mint_with_permanent_delegate(Pubkey::new_unique());
        let permanent_view = view_with_mint(mint, permanent_delegate);
        assert!(
            adapter.load_mint(mint, &permanent_view).is_err(),
            "permanent delegate must be rejected by default"
        );

        let len = ExtensionType::try_calculate_account_len::<Mint>(&[
            ExtensionType::ConfidentialTransferMint,
        ])
        .expect("ct len");
        let mut ct_data = vec![0u8; len];
        {
            let mut state =
                StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut ct_data).expect("uninit");
            state.base.is_initialized = true;
            state.base.decimals = 6;
            state.pack_base();
            state.init_account_type().expect("type");
            state
                .init_extension::<ConfidentialTransferMint>(true)
                .expect("ct");
        }
        let ct_view = view_with_mint(mint, ct_data);
        assert!(
            adapter.load_mint(mint, &ct_view).is_err(),
            "confidential transfer mint must be rejected by default"
        );

        let frozen =
            token_2022_mint_with_default_state(spl_token_2022::state::AccountState::Frozen as u8);
        let frozen_view = view_with_mint(mint, frozen);
        let frozen_error = adapter
            .load_mint(mint, &frozen_view)
            .expect_err("frozen-by-default token accounts cannot be created by the swap composer");
        assert!(
            frozen_error.to_string().contains("cannot thaw the ATA"),
            "unexpected default-account-state error: {frozen_error}"
        );

        let initialized = token_2022_mint_with_default_state(
            spl_token_2022::state::AccountState::Initialized as u8,
        );
        let initialized_view = view_with_mint(mint, initialized);
        assert!(adapter.load_mint(mint, &initialized_view).is_ok());
    }

    fn write_u64_at(d: &mut [u8], at: usize, v: u64) {
        d[at..at + 8].copy_from_slice(&v.to_le_bytes());
    }

    fn write_u128_at(d: &mut [u8], at: usize, v: u128) {
        d[at..at + 16].copy_from_slice(&v.to_le_bytes());
    }

    fn write_pubkey_at(d: &mut [u8], at: usize, v: &Pubkey) {
        d[at..at + 32].copy_from_slice(&v.to_bytes());
    }

    /// Pool bytes for builder-guard tests, mirroring the synthetic fixtures
    /// in `tests/fixtures.rs`: sqrt price 1.0 (Q64.64), 10^6 tracked on both
    /// sides, cliff fee 400_000 over 1e9. Only the fee-mode bytes vary.
    fn builder_guard_pool_bytes(
        mint_a: &Pubkey,
        mint_b: &Pubkey,
        vault_a: &Pubkey,
        vault_b: &Pubkey,
        collect_fee_mode: u8,
        base_fee_mode: u8,
    ) -> Vec<u8> {
        let q64: u128 = 1u128 << 64;
        let mut d = vec![0u8; POOL_ACCOUNT_LEN];
        d[..8].copy_from_slice(&POOL_DISCRIMINATOR);
        write_u64_at(&mut d, state::off::BASE_FEE_CLIFF_NUMERATOR, 400_000);
        d[state::off::BASE_FEE_MODE] = base_fee_mode;
        d[state::off::PROTOCOL_FEE_PERCENT] = 20;
        write_u128_at(&mut d, state::off::INIT_SQRT_PRICE, q64);
        write_pubkey_at(&mut d, state::off::TOKEN_A_MINT, mint_a);
        write_pubkey_at(&mut d, state::off::TOKEN_B_MINT, mint_b);
        write_pubkey_at(&mut d, state::off::TOKEN_A_VAULT, vault_a);
        write_pubkey_at(&mut d, state::off::TOKEN_B_VAULT, vault_b);
        write_u128_at(&mut d, state::off::LIQUIDITY, 1_000_000u128 * q64);
        write_u128_at(&mut d, state::off::SQRT_MIN_PRICE, q64 / 2);
        write_u128_at(&mut d, state::off::SQRT_MAX_PRICE, 2 * q64);
        write_u128_at(&mut d, state::off::SQRT_PRICE, q64);
        write_u64_at(&mut d, state::off::ACTIVATION_POINT, 1);
        d[state::off::ACTIVATION_TYPE] = state::ACTIVATION_TYPE_TIMESTAMP;
        d[state::off::POOL_STATUS] = state::POOL_STATUS_ENABLE;
        d[state::off::COLLECT_FEE_MODE] = collect_fee_mode;
        write_u64_at(&mut d, state::off::TOKEN_A_AMOUNT, 1_000_000);
        write_u64_at(&mut d, state::off::TOKEN_B_AMOUNT, 1_000_000);
        d[state::off::LAYOUT_VERSION] = state::LAYOUT_VERSION_TRACKED_AMOUNTS;
        d
    }

    fn builder_guard_snap(pubkey: &Pubkey, owner: &Pubkey, data: Vec<u8>) -> AccountSnapshot {
        AccountSnapshot {
            pubkey: *pubkey,
            owner: *owner,
            data: Arc::from(data),
            slot: Slot(100),
            write_version: WriteVersion(1),
            provider: ProviderId::new("test"),
            received_at_ns: UnixTimestampNs(0),
        }
    }

    /// Adapter, pool key, view, and a fabricated quote whose provenance
    /// digests honestly match the supplied account bytes — exactly what an
    /// attacker who observed the accounts could produce, so the builder's
    /// digest-parity check alone would let it through.
    fn builder_guard_fixture(
        collect_fee_mode: u8,
        base_fee_mode: u8,
    ) -> (DammV2Adapter, Pubkey, SnapshotView, ProtocolQuote) {
        let adapter = DammV2Adapter::mainnet(10).expect("adapter");
        let pool = Pubkey::new_unique();
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();
        let vault_a = Pubkey::find_program_address(
            &[TOKEN_VAULT_SEED, mint_a.as_ref(), pool.as_ref()],
            &DAMM_V2_PROGRAM_ID,
        )
        .0;
        let vault_b = Pubkey::find_program_address(
            &[TOKEN_VAULT_SEED, mint_b.as_ref(), pool.as_ref()],
            &DAMM_V2_PROGRAM_ID,
        )
        .0;
        let pool_bytes = builder_guard_pool_bytes(
            &mint_a,
            &mint_b,
            &vault_a,
            &vault_b,
            collect_fee_mode,
            base_fee_mode,
        );
        let snaps = vec![
            builder_guard_snap(&pool, &DAMM_V2_PROGRAM_ID, pool_bytes),
            builder_guard_snap(&mint_a, &spl_token::ID, vec![0u8; 82]),
            builder_guard_snap(&mint_b, &spl_token::ID, vec![0u8; 82]),
            builder_guard_snap(&vault_a, &spl_token::ID, vec![0u8; 165]),
            builder_guard_snap(&vault_b, &spl_token::ID, vec![0u8; 165]),
        ];
        let clock = ClockContext {
            slot: Slot(100),
            epoch: 1,
            unix_timestamp: 1_700_000_000,
        };
        let provenance = QuoteProvenance::from_snapshots(&clock, UnixTimestampNs(0), snaps.iter());
        let required_accounts: Vec<Pubkey> = snaps.iter().map(|s| s.pubkey).collect();
        let entries: HashMap<Pubkey, AccountSnapshot> =
            snaps.into_iter().map(|s| (s.pubkey, s)).collect();
        let view = SnapshotView::new(clock, entries);
        let quote = ProtocolQuote {
            amount_out: 1,
            consumed_input: 100_000,
            fee: 0,
            fee_mint: mint_a,
            protocol_fee: 0,
            creator_fee: 0,
            creator_fee_mint: mint_a,
            creator_fee_on_output: false,
            input_transfer_fee: 0,
            output_transfer_fee: 0,
            execution_price_x64: Some(1),
            spot_price_x64: Some(1),
            price_impact_bps: Some(0),
            next_initialized_tick: None,
            swap_for_y: SwapForY(true),
            end_bin: None,
            traversed_aux_accounts: Vec::new(),
            required_accounts,
            provenance,
        };
        (adapter, pool, view, quote)
    }

    #[test]
    fn build_swap_instruction_allows_rate_limiter_pools() {
        // cp-amm 0.2.6 removed the rate limiter: existing RateLimiter pools
        // charge the cliff fee flat and `swap2` needs no instructions
        // sysvar, so they build like any other pool for every collect mode.
        for collect_fee_mode in [
            state::COLLECT_FEE_MODE_BOTH_TOKEN,
            state::COLLECT_FEE_MODE_ONLY_B,
            state::COLLECT_FEE_MODE_COMPOUNDING,
        ] {
            let (adapter, pool, view, quote) =
                builder_guard_fixture(collect_fee_mode, fees::BASE_FEE_MODE_RATE_LIMITER);
            let ix = adapter
                .build_swap_instruction(
                    &pool,
                    &view,
                    &quote,
                    1,
                    &Pubkey::new_unique(),
                    &Pubkey::new_unique(),
                    &Pubkey::new_unique(),
                )
                .expect("RateLimiter pool must build post-0.2.6");
            assert_eq!(ix.accounts.len(), SWAP_INSTRUCTION_ACCOUNTS);
            assert_eq!(ix.data.len(), 25);
        }

        // Supported collect-fee modes on a supported base-fee mode must
        // still build the `swap2` 14-account / 25-byte instruction.
        for collect_fee_mode in [
            state::COLLECT_FEE_MODE_BOTH_TOKEN,
            state::COLLECT_FEE_MODE_ONLY_B,
            state::COLLECT_FEE_MODE_COMPOUNDING,
        ] {
            let (adapter, pool, view, quote) =
                builder_guard_fixture(collect_fee_mode, fees::BASE_FEE_MODE_TIME_LINEAR);
            let ix = adapter
                .build_swap_instruction(
                    &pool,
                    &view,
                    &quote,
                    1,
                    &Pubkey::new_unique(),
                    &Pubkey::new_unique(),
                    &Pubkey::new_unique(),
                )
                .expect("supported pool must still build");
            assert_eq!(ix.accounts.len(), SWAP_INSTRUCTION_ACCOUNTS);
            assert_eq!(ix.data.len(), 25);
            assert_eq!(&ix.data[..8], SWAP2_DISCRIMINATOR.as_slice());
            assert_eq!(ix.data[24], SWAP_MODE_EXACT_IN);
        }
    }

    #[test]
    fn build_swap_instruction_emits_exact_swap2_bytes() {
        // `builder_guard_fixture` quotes consumed_input = 100_000.
        // Expected: swap2 disc || 100_000 u64 LE || 74_000 u64 LE || mode 0.
        let (adapter, pool, view, quote) = builder_guard_fixture(
            state::COLLECT_FEE_MODE_BOTH_TOKEN,
            fees::BASE_FEE_MODE_TIME_LINEAR,
        );
        assert_eq!(quote.consumed_input, 100_000);
        let ix = adapter
            .build_swap_instruction(
                &pool,
                &view,
                &quote,
                74_000,
                &Pubkey::new_unique(),
                &Pubkey::new_unique(),
                &Pubkey::new_unique(),
            )
            .expect("supported pool must build swap2");
        assert_eq!(ix.accounts.len(), SWAP_INSTRUCTION_ACCOUNTS);
        let expected: [u8; 25] = [
            65, 75, 63, 76, 235, 91, 91, 136, // sha256("global:swap2")[..8]
            0xa0, 0x86, 0x01, 0, 0, 0, 0, 0, // amount_0 = 100_000 LE
            0x10, 0x21, 0x01, 0, 0, 0, 0, 0, // amount_1 = 74_000 LE
            0, // swap_mode = ExactIn
        ];
        assert_eq!(ix.data.as_slice(), expected.as_slice());
    }

    #[test]
    fn custom_program_id_is_used_for_referral_none_sentinel() {
        let custom_program = Pubkey::new_unique();
        let adapter = DammV2Adapter::new(custom_program, 10, 25).expect("adapter");
        assert_eq!(adapter.program_id, custom_program);
        assert_ne!(adapter.program_id, DAMM_V2_PROGRAM_ID);
    }
}
