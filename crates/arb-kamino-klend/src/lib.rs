#![forbid(unsafe_code)]
#![cfg_attr(not(ci), warn(missing_docs))]
#![allow(unexpected_cfgs)]
//! Kamino kLend flash-loan adapter.
//!
//! Invariants (docs/04, docs/07, AGENTS.md):
//! - Fee math replicates the on-chain `ReserveFees::calculate_fees` for the
//!   exact path this adapter exercises (exclusive calculation, no referrer),
//!   using the official `klend-interface` `Fraction` (U68F60) — bit-identical
//!   to the program's own arithmetic. The live rate is reserve
//!   `flash_loan_fee_sf` (`flashLoanFeeSf`). 0.001% is a historical market
//!   example only (USDC on the SOL/BTC market), not a global constant and
//!   never a fallback: a missing/undecodable reserve or the `u64::MAX`
//!   disabled sentinel fails closed (`None`/reject). An optional local
//!   floor may only raise the modelled rate via
//!   `max(live_reserve_sf, minimum_flash_loan_fee_sf)`; the adapter's own
//!   default floor is 0 (no assumed rate).
//! - Reserves with `flash_loan_fee_sf == u64::MAX` (flash loans disabled),
//!   emergency mode, non-active status, or insufficient available liquidity
//!   are rejected explicitly — never silently assumed tradable.
//! - Flash borrow and repay are top-level instructions. CPI is forbidden.
//!   Captured `flash_ixs.rs` checks those constraints and does not compute the fee.
//! - The adapter is pure: only [`SnapshotView`] inputs, no RPC.
//! - Instruction building is guarded by quote-time provenance digests.

use arb_errors::{ArbError, ArbResult, DecodeError, FlashLoanError, MathError};
use arb_protocol_interface::{DexAdapter, FlashLoanSource, FlashLoanTerms, ProtocolQuote};
use arb_types::{now_unix_ns, AccountSnapshot, QuoteProvenance, SnapshotView, SwapForY, TokenPair};
use klend_interface::instructions::flash::{
    flash_borrow_reserve_liquidity, flash_repay_reserve_liquidity,
    FlashBorrowReserveLiquidityAccounts, FlashRepayReserveLiquidityAccounts,
};
use klend_interface::pda;
use klend_interface::state::{from_account_data, Reserve};
use klend_interface::Fraction;
use klend_interface::KLEND_PROGRAM_ID;
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;
use spl_token_2022::extension::{
    transfer_fee::TransferFeeConfig, BaseStateWithExtensions, ExtensionType, StateWithExtensions,
};
use spl_token_2022::state::{Account as TokenAccountState, Mint};

/// u64::MAX flash-loan fee marks the reserve as flash-loan disabled on chain.
const FLASH_LOAN_DISABLED_SENTINEL: u64 = u64::MAX;

/// Kamino kLend reserve status: 0 = Active.
const RESERVE_STATUS_ACTIVE: u8 = 0;

fn protocol_err(context: &str, e: impl std::fmt::Display) -> ArbError {
    ArbError::Protocol(format!("{context}: {e}"))
}

/// Kamino kLend flash-loan source. [`FlashLoanSource`] implementation.
#[derive(Debug, Clone)]
pub struct KaminoKlendAdapter {
    program_id: Pubkey,
    max_slot_skew: u64,
    /// Conservative model floor; never mutates the on-chain reserve fee.
    minimum_flash_loan_fee_sf: u64,
}

impl KaminoKlendAdapter {
    /// Returns the configured kLend program id for this adapter.
    pub fn program_id(&self) -> Pubkey {
        self.program_id
    }

    /// KLend program address (identical on mainnet and devnet).
    pub fn devnet_program_id() -> Pubkey {
        KLEND_PROGRAM_ID
    }

    /// Creates an adapter for `program_id` with no modeled fee floor.
    pub fn new(program_id: Pubkey, max_slot_skew: u64) -> Self {
        Self {
            program_id,
            max_slot_skew,
            minimum_flash_loan_fee_sf: 0,
        }
    }

    /// Apply a conservative minimum fee rate to modeled repayment.
    /// The actual on-chain program still reads its reserve configuration.
    /// This floor is only ever combined with a decoded live reserve rate as
    /// `max(live_sf, floor)`; it is never substituted when the reserve is
    /// missing, undecodable, or disabled (`u64::MAX` sentinel).
    pub fn with_minimum_flash_loan_fee_sf(mut self, fee_sf: u64) -> ArbResult<Self> {
        const SF_ONE: u64 = 1u64 << 60;
        if fee_sf > SF_ONE {
            return Err(ArbError::Protocol(format!(
                "minimum flash-loan fee {fee_sf} exceeds 2^60 (100%)"
            )));
        }
        self.minimum_flash_loan_fee_sf = fee_sf;
        Ok(self)
    }

    /// Returns the conservative modeled flash-loan fee floor (U68F60), if any.
    pub fn minimum_flash_loan_fee_sf(&self) -> u64 {
        self.minimum_flash_loan_fee_sf
    }

    /// Effective modelled rate for an already-validated reserve:
    /// `max(live_reserve_sf, floor)`. Callers must run
    /// `validate_flash_loanable` first so the `u64::MAX` disabled sentinel
    /// never reaches here as a usable rate.
    fn applied_flash_loan_fee_sf(&self, reserve: &Reserve) -> u64 {
        reserve
            .config
            .fees
            .flash_loan_fee_sf
            .max(self.minimum_flash_loan_fee_sf)
    }

    /// Mainnet adapter.
    pub fn mainnet(max_slot_skew: u64) -> Self {
        Self::new(KLEND_PROGRAM_ID, max_slot_skew)
    }

    /// Devnet adapter. KLend deploys at the same program address on devnet.
    pub fn devnet(max_slot_skew: u64) -> Self {
        Self::new(KLEND_PROGRAM_ID, max_slot_skew)
    }

    /// Decode and validate a raw `Reserve` account snapshot.
    pub fn decode_reserve(&self, snap: &AccountSnapshot) -> ArbResult<Reserve> {
        if snap.owner != self.program_id {
            return Err(DecodeError::Owner {
                expected: self.program_id.to_string(),
                actual: snap.owner.to_string(),
            }
            .into());
        }
        // from_account_data checks discriminator + length + alignment.
        let reserve = from_account_data::<Reserve>(&snap.data)
            .copied()
            .map_err(|e| protocol_err("reserve decode", e))?;
        // Token program was added inside the old ReserveLiquidity padding.
        // Legacy reserves created before that layout change retain Pubkey::default();
        // the flash-borrow instruction validates the supplied program against the
        // mint owner, so resolve that legacy case from the mint snapshot below.
        let stored_token_program = reserve.liquidity.token_program;
        if stored_token_program != Pubkey::default()
            && stored_token_program != spl_token::ID
            && stored_token_program != spl_token_2022::ID
        {
            return Err(ArbError::Protocol(format!(
                "reserve liquidity token program {stored_token_program} is not spl_token or spl_token_2022"
            )));
        }
        Ok(reserve)
    }

    fn reserve_from_view(&self, reserve: &Pubkey, view: &SnapshotView) -> ArbResult<Reserve> {
        view.coherent(self.max_slot_skew)?;
        let snap = view.require(reserve)?;
        self.decode_reserve(snap)
    }

    fn required_account_list(&self, reserve: &Pubkey, decoded: &Reserve) -> Vec<Pubkey> {
        vec![
            *reserve,
            decoded.lending_market,
            decoded.liquidity.mint_pubkey,
            // Existing mainnet reserves store the actual vault account keys in
            // Reserve. Include both in quote provenance; do not re-derive them.
            decoded.liquidity.supply_vault,
            decoded.liquidity.fee_vault,
        ]
    }

    /// Replicate the on-chain flash-loan fee math for the exact path used:
    /// `FeeCalculation::Exclusive`, no referrer.
    ///
    /// Returns the origination fee (all of it protocol fee; referral fee is 0
    /// without a referrer account).
    fn calculate_origination_fee(
        reserve: &Reserve,
        amount: u64,
        minimum_flash_loan_fee_sf: u64,
    ) -> ArbResult<u64> {
        // Fail closed on the live per-reserve field itself, independent of
        // callers: the disabled sentinel and any rate above 100% are never
        // modelled, and there is no assumed-rate fallback (the historical
        // 0.001% docs example is not a fee). Only then apply the optional
        // local floor as `max(live_sf, floor)`.
        const SF_ONE: u64 = 1u64 << 60;
        let live_sf = reserve.config.fees.flash_loan_fee_sf;
        if live_sf == FLASH_LOAN_DISABLED_SENTINEL {
            return Err(ArbError::FlashLoan(FlashLoanError::Decode(
                "flash loans are disabled on this reserve (fee sentinel)".into(),
            )));
        }
        if live_sf > SF_ONE {
            return Err(ArbError::FlashLoan(FlashLoanError::Decode(format!(
                "reserve flash_loan_fee_sf {live_sf} exceeds 2^60 (100%); refusing to model fee"
            ))));
        }
        let flash_loan_fee_sf = u128::from(live_sf.max(minimum_flash_loan_fee_sf));
        let amount_f = Fraction::from_num(amount);

        if flash_loan_fee_sf == 0 || amount == 0 {
            return Ok(0);
        }

        let rate = Fraction::from_bits(flash_loan_fee_sf);
        let fee_amount_f = amount_f.checked_mul(rate).ok_or(MathError::MulOverflow)?;
        let fee_f = fee_amount_f.max(Fraction::ONE);
        if fee_f >= amount_f {
            return Err(ArbError::Math(MathError::BorrowTooSmall));
        }
        // On chain: `origination_fee_f.to_round::<u64>()` = round-half-away-from-zero.
        let fee: u64 = fee_f.round().to_num::<u64>();
        Ok(fee)
    }

    /// Advisory fee fraction for the sizing model (docs/11):
    /// `fee ≈ amount * flash_loan_fee_sf / 2^60` before the on-chain minimum
    /// (1 unit) and rounding are applied, so it slightly underestimates the
    /// fee on tiny borrows. Returns `Some((0, 1 << 60))` when the reserve is
    /// flash-loanable at 0% fee, and `None` when disabled/inactive/emergency
    /// or the live effective rate exceeds 100% (never an assumed fallback).
    fn flash_fee_fraction_for(
        reserve: &Reserve,
        minimum_flash_loan_fee_sf: u64,
    ) -> Option<(u64, u64)> {
        Self::validate_flash_loanable(reserve).ok()?;
        let sf = reserve
            .config
            .fees
            .flash_loan_fee_sf
            .max(minimum_flash_loan_fee_sf);
        // A live rate above 100% cannot be sized; fail closed (`None`)
        // rather than handing sizing a >1 fraction or any assumed rate.
        if sf > (1u64 << 60) {
            return None;
        }
        Some((sf, 1u64 << 60))
    }

    /// Mirror the liquidity-mint extension allowlist enforced by KLend.
    /// Unsupported or behavior-changing extensions fail closed before route sizing.
    fn validate_liquidity_mint_extensions(snapshot: &AccountSnapshot) -> ArbResult<()> {
        if snapshot.owner == spl_token::ID {
            return Ok(());
        }
        if snapshot.owner != spl_token_2022::ID {
            return Err(ArbError::Protocol(format!(
                "Kamino liquidity mint {} has unsupported token program {}",
                snapshot.pubkey, snapshot.owner
            )));
        }

        let mint = StateWithExtensions::<Mint>::unpack(&snapshot.data)
            .map_err(|error| protocol_err("Kamino Token-2022 liquidity mint decode", error))?;
        let extensions = mint
            .get_extension_types()
            .map_err(|error| protocol_err("Kamino Token-2022 mint extension decode", error))?;

        for extension in extensions {
            let supported = matches!(
                extension,
                ExtensionType::ConfidentialTransferFeeConfig
                    | ExtensionType::ConfidentialTransferMint
                    | ExtensionType::MintCloseAuthority
                    | ExtensionType::MetadataPointer
                    | ExtensionType::PermanentDelegate
                    | ExtensionType::TransferFeeConfig
                    | ExtensionType::TokenMetadata
                    | ExtensionType::TransferHook
                    | ExtensionType::DefaultAccountState
                    | ExtensionType::Pausable
                    | ExtensionType::ScaledUiAmount
                    | ExtensionType::CpiGuard
            );
            if !supported {
                return Err(ArbError::Protocol(format!(
                    "Kamino liquidity mint {} has unsupported Token-2022 extension {:?}",
                    snapshot.pubkey, extension
                )));
            }

            match extension {
                ExtensionType::TransferFeeConfig => {
                    let fee = mint
                        .get_extension::<spl_token_2022::extension::transfer_fee::TransferFeeConfig>()
                        .map_err(|error| protocol_err("Kamino transfer-fee extension decode", error))?;
                    let older_bps = u16::from(fee.older_transfer_fee.transfer_fee_basis_points);
                    let newer_bps = u16::from(fee.newer_transfer_fee.transfer_fee_basis_points);
                    if older_bps != 0 || newer_bps != 0 {
                        return Err(ArbError::Protocol(format!(
                            "Kamino liquidity mint {} has non-zero Token-2022 transfer fees (older_bps={older_bps}, newer_bps={newer_bps})",
                            snapshot.pubkey
                        )));
                    }
                }
                ExtensionType::PermanentDelegate => {
                    let permanent_delegate = mint
                        .get_extension::<spl_token_2022::extension::permanent_delegate::PermanentDelegate>()
                        .map_err(|error| {
                            protocol_err("Kamino permanent-delegate extension decode", error)
                        })?;
                    let delegate: Option<Pubkey> = permanent_delegate.delegate.into();
                    if delegate.is_some() {
                        return Err(ArbError::Protocol(format!(
                            "Kamino liquidity mint {} has a Token-2022 permanent delegate; refusing an externally seizeable loan asset",
                            snapshot.pubkey
                        )));
                    }
                }
                ExtensionType::TransferHook => {
                    let hook = mint
                        .get_extension::<spl_token_2022::extension::transfer_hook::TransferHook>()
                        .map_err(|error| {
                            protocol_err("Kamino transfer-hook extension decode", error)
                        })?;
                    let authority: Option<Pubkey> = hook.authority.into();
                    let program_id: Option<Pubkey> = hook.program_id.into();
                    if authority.is_some() || program_id.is_some() {
                        return Err(ArbError::Protocol(format!(
                            "Kamino liquidity mint {} has an active or still-authorized Token-2022 transfer hook",
                            snapshot.pubkey
                        )));
                    }
                }
                ExtensionType::ConfidentialTransferMint => {
                    let confidential = mint
                        .get_extension::<spl_token_2022::extension::confidential_transfer::ConfidentialTransferMint>()
                        .map_err(|error| protocol_err("Kamino confidential-transfer mint extension decode", error))?;
                    if bool::from(confidential.auto_approve_new_accounts) {
                        return Err(ArbError::Protocol(format!(
                            "Kamino liquidity mint {} auto-approves confidential accounts",
                            snapshot.pubkey
                        )));
                    }
                }
                // Pausable is admitted only while unpaused (a paused mint
                // rejects every transfer, including flash borrow/repay);
                // ScaledUiAmount and CpiGuard are passive for raw amounts.
                ExtensionType::Pausable => {
                    let config = mint
                        .get_extension::<spl_token_2022::extension::pausable::PausableConfig>()
                        .map_err(|error| protocol_err("Kamino pausable extension decode", error))?;
                    if config.paused.0 != 0 {
                        return Err(ArbError::Protocol(format!(
                            "Kamino liquidity mint {} is paused (Pausable extension); transfers would fail",
                            snapshot.pubkey
                        )));
                    }
                }
                ExtensionType::DefaultAccountState => {
                    let default_state = mint
                        .get_extension::<spl_token_2022::extension::default_account_state::DefaultAccountState>()
                        .map_err(|error| protocol_err("Kamino default-account-state extension decode", error))?;
                    let state = default_state.state;
                    if state != spl_token_2022::state::AccountState::Initialized as u8 {
                        return Err(ArbError::Protocol(format!(
                            "Kamino liquidity mint {} creates non-initialized token accounts by default (state={state}); flash-borrow ATAs cannot be safely thawed by this adapter",
                            snapshot.pubkey
                        )));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Mirror KLend's accepted Token-2022 token-account extension set and
    /// confidential-transfer invariants for Reserve vaults.
    fn validate_liquidity_token_account_extensions(snapshot: &AccountSnapshot) -> ArbResult<()> {
        if snapshot.owner == spl_token::ID {
            return Ok(());
        }
        if snapshot.owner != spl_token_2022::ID {
            return Err(ArbError::Protocol(format!(
                "Kamino liquidity token account {} has unsupported token program {}",
                snapshot.pubkey, snapshot.owner
            )));
        }

        let account = StateWithExtensions::<TokenAccountState>::unpack(&snapshot.data)
            .map_err(|error| protocol_err("Kamino Token-2022 liquidity account decode", error))?;
        let extensions = account
            .get_extension_types()
            .map_err(|error| protocol_err("Kamino Token-2022 account extension decode", error))?;
        for extension in extensions {
            let supported = matches!(
                extension,
                ExtensionType::ConfidentialTransferFeeAmount
                    | ExtensionType::ConfidentialTransferAccount
                    | ExtensionType::TransferFeeAmount
                    | ExtensionType::TransferHookAccount
                    | ExtensionType::ImmutableOwner
            );
            if !supported {
                return Err(ArbError::Protocol(format!(
                    "Kamino liquidity token account {} has unsupported Token-2022 extension {:?}",
                    snapshot.pubkey, extension
                )));
            }

            if extension == ExtensionType::ConfidentialTransferAccount {
                let confidential = account
                    .get_extension::<spl_token_2022::extension::confidential_transfer::ConfidentialTransferAccount>()
                    .map_err(|error| protocol_err("Kamino confidential-transfer account extension decode", error))?;
                if bool::from(confidential.allow_confidential_credits)
                    || !bool::from(confidential.allow_non_confidential_credits)
                    || confidential.closable().is_err()
                {
                    return Err(ArbError::Protocol(format!(
                        "Kamino liquidity token account {} has unsupported confidential-transfer state",
                        snapshot.pubkey
                    )));
                }
            }
        }
        Ok(())
    }

    fn validate_liquidity_vault_account(
        view: &SnapshotView,
        vault_key: &Pubkey,
        expected_mint: &Pubkey,
        expected_authority: &Pubkey,
        expected_token_program: &Pubkey,
        label: &str,
    ) -> ArbResult<()> {
        let snapshot = view.require(vault_key)?;
        if snapshot.owner != *expected_token_program {
            return Err(DecodeError::Owner {
                expected: expected_token_program.to_string(),
                actual: snapshot.owner.to_string(),
            }
            .into());
        }
        let unpacked = StateWithExtensions::<TokenAccountState>::unpack(&snapshot.data)
            .map_err(|error| protocol_err(&format!("{label} token account decode"), error))?;
        if unpacked.base.mint != *expected_mint {
            return Err(ArbError::Protocol(format!(
                "reserve {label} vault {vault_key} mint {} does not match reserve liquidity mint {expected_mint}",
                unpacked.base.mint
            )));
        }
        if unpacked.base.owner != *expected_authority {
            return Err(ArbError::Protocol(format!(
                "reserve {label} vault {vault_key} authority {} does not match lending market authority {expected_authority}",
                unpacked.base.owner
            )));
        }
        if unpacked.base.state != spl_token_2022::state::AccountState::Initialized {
            return Err(ArbError::Protocol(format!(
                "reserve {label} vault {vault_key} is not initialized"
            )));
        }
        Self::validate_liquidity_token_account_extensions(snapshot)?;
        Ok(())
    }

    /// Resolve the token program from the mint owner when reading a legacy
    /// reserve whose token_program field still occupies zeroed historical padding.
    /// KLend's flash-borrow account constraints validate this explicit program
    /// against the mint owner; the two Reserve vaults are independently checked
    /// below against the same program, mint and lending-market authority.
    fn resolve_liquidity_token_program(
        decoded: &Reserve,
        view: &SnapshotView,
    ) -> ArbResult<Pubkey> {
        let mint_snapshot = view.require(&decoded.liquidity.mint_pubkey)?;
        let actual_program = mint_snapshot.owner;
        if actual_program != spl_token::ID && actual_program != spl_token_2022::ID {
            return Err(ArbError::Protocol(format!(
                "Kamino liquidity mint {} is owned by unsupported token program {actual_program}",
                decoded.liquidity.mint_pubkey
            )));
        }

        let stored_program = decoded.liquidity.token_program;
        if stored_program != Pubkey::default() && stored_program != actual_program {
            return Err(DecodeError::Owner {
                expected: stored_program.to_string(),
                actual: actual_program.to_string(),
            }
            .into());
        }

        Self::validate_liquidity_mint_extensions(mint_snapshot)?;
        Ok(actual_program)
    }

    /// Existing deployed reserves carry their vault addresses in the Reserve
    /// account. Some legacy mainnet reserves do not match the SDK's current
    /// `reserve_liq_supply`/`fee_receiver` PDA helpers. Trust the decoded keys
    /// only after verifying both token accounts' program, mint and authority.
    fn validate_reserve_liquidity_vaults(
        program_id: &Pubkey,
        view: &SnapshotView,
        decoded: &Reserve,
    ) -> ArbResult<Pubkey> {
        let token_program = Self::resolve_liquidity_token_program(decoded, view)?;
        let (market_authority, _) =
            pda::lending_market_authority(program_id, &decoded.lending_market);
        Self::validate_liquidity_vault_account(
            view,
            &decoded.liquidity.supply_vault,
            &decoded.liquidity.mint_pubkey,
            &market_authority,
            &token_program,
            "supply",
        )?;
        Self::validate_liquidity_vault_account(
            view,
            &decoded.liquidity.fee_vault,
            &decoded.liquidity.mint_pubkey,
            &market_authority,
            &token_program,
            "fee",
        )?;
        Ok(token_program)
    }

    fn validate_flash_loanable(reserve: &Reserve) -> ArbResult<()> {
        if reserve.status() != RESERVE_STATUS_ACTIVE {
            return Err(ArbError::FlashLoan(FlashLoanError::Decode(format!(
                "reserve status {} is not active",
                reserve.status()
            ))));
        }
        if reserve.is_emergency_mode() {
            return Err(ArbError::FlashLoan(FlashLoanError::Decode(
                "reserve is in emergency mode".into(),
            )));
        }
        if reserve.config.fees.flash_loan_fee_sf == FLASH_LOAN_DISABLED_SENTINEL {
            return Err(ArbError::FlashLoan(FlashLoanError::Decode(
                "flash loans are disabled on this reserve (fee sentinel)".into(),
            )));
        }
        Ok(())
    }
}

impl FlashLoanSource for KaminoKlendAdapter {
    fn program_id(&self) -> Pubkey {
        self.program_id
    }

    fn flash_loan_terms(
        &self,
        reserve: &Pubkey,
        view: &SnapshotView,
        amount: u64,
    ) -> ArbResult<FlashLoanTerms> {
        if amount == 0 {
            return Err(ArbError::FlashLoan(FlashLoanError::Decode(
                "flash loan amount is zero".into(),
            )));
        }
        let decoded = self.reserve_from_view(reserve, view)?;
        Self::validate_flash_loanable(&decoded)?;

        let available = decoded.available_liquidity();
        if available < amount {
            return Err(ArbError::FlashLoan(FlashLoanError::InsufficientLiquidity {
                need: amount,
                have: available,
            }));
        }
        let token_program =
            Self::validate_reserve_liquidity_vaults(&self.program_id, view, &decoded)?;
        let required_accounts = self.required_account_list(reserve, &decoded);
        let snapshot_refs: Vec<&AccountSnapshot> = required_accounts
            .iter()
            .map(|key| view.require(key))
            .collect::<Result<Vec<_>, _>>()?;

        if token_program == spl_token_2022::ID {
            let mint_snap = view.require(&decoded.liquidity.mint_pubkey)?;
            let unpacked = StateWithExtensions::<Mint>::unpack(&mint_snap.data)
                .map_err(|error| protocol_err("reserve mint decode", error))?;
            let extension_types = unpacked
                .get_extension_types()
                .map_err(|error| protocol_err("reserve mint extension decode", error))?;
            if extension_types.contains(&ExtensionType::TransferFeeConfig) {
                let config = unpacked
                    .get_extension::<TransferFeeConfig>()
                    .map_err(|error| protocol_err("reserve mint transfer-fee decode", error))?;
                let epoch_fee = config.get_epoch_fee(view.clock.epoch);
                let fee_amount = epoch_fee.calculate_fee(amount).ok_or_else(|| {
                    ArbError::FlashLoan(FlashLoanError::Decode(
                        "flash-loaned mint Token-2022 transfer fee overflow".into(),
                    ))
                })?;
                if fee_amount > 0 {
                    return Err(ArbError::FlashLoan(FlashLoanError::Decode(format!(
                        "flash-loaned mint {} has non-zero Token-2022 transfer fee ({fee_amount}); unsupported for flash borrow/repay",
                        decoded.liquidity.mint_pubkey
                    ))));
                }
            }
        }

        let origination_fee =
            Self::calculate_origination_fee(&decoded, amount, self.minimum_flash_loan_fee_sf)?;

        Ok(FlashLoanTerms {
            principal: amount,
            repay_amount: amount,
            origination_fee,
            mint: decoded.liquidity.mint_pubkey,
            required_accounts,
            provenance: QuoteProvenance::from_snapshots(&view.clock, now_unix_ns(), snapshot_refs),
        })
    }

    fn build_flash_instructions(
        &self,
        reserve: &Pubkey,
        view: &SnapshotView,
        terms: &FlashLoanTerms,
        user: &Pubkey,
        user_destination_liquidity: &Pubkey,
        repay_source_liquidity: &Pubkey,
        borrow_instruction_index: u8,
    ) -> ArbResult<(Instruction, Instruction)> {
        terms.validate()?;
        let amount = terms.principal;
        if amount == 0 {
            return Err(ArbError::FlashLoan(FlashLoanError::Decode(
                "flash loan amount is zero".into(),
            )));
        }
        view.coherent(self.max_slot_skew)?;

        // Parity guard: the reserve/mint/market state this instruction pair is
        // built from must be bit-identical to the state the terms came from.
        let decoded = self.reserve_from_view(reserve, view)?;
        let required = self.required_account_list(reserve, &decoded);
        let mut current_digests: Vec<(Pubkey, u64)> = required
            .iter()
            .map(|key| {
                view.require(key)
                    .map(|s| (s.pubkey, s.data_digest()))
                    .map_err(ArbError::from)
            })
            .collect::<ArbResult<Vec<_>>>()?;
        current_digests.sort_unstable();
        if current_digests != terms.provenance.account_digests {
            return Err(ArbError::Protocol(
                "flash-loan terms drifted from current snapshot state; re-quote required".into(),
            ));
        }

        Self::validate_flash_loanable(&decoded)?;
        let expected_modeled_fee = Self::calculate_origination_fee(
            &decoded,
            terms.principal,
            self.minimum_flash_loan_fee_sf,
        )?;
        if terms.origination_fee != expected_modeled_fee {
            return Err(ArbError::Protocol(format!(
                "flash-loan fee terms drifted: quote {}, current modeled fee {}",
                terms.origination_fee, expected_modeled_fee
            )));
        }
        let available = decoded.available_liquidity();
        if available < amount {
            return Err(ArbError::FlashLoan(FlashLoanError::InsufficientLiquidity {
                need: amount,
                have: available,
            }));
        }
        if terms.mint != decoded.liquidity.mint_pubkey {
            return Err(ArbError::Protocol(
                "flash-loan terms mint mismatch with reserve state".into(),
            ));
        }

        let token_program =
            Self::validate_reserve_liquidity_vaults(&self.program_id, view, &decoded)?;
        let (lending_market_authority, _bump) =
            pda::lending_market_authority(&self.program_id, &decoded.lending_market);

        // Referrer is intentionally None: the fee math above assumes no
        // referrer fee is assessed.
        let borrow_ix = flash_borrow_reserve_liquidity(
            FlashBorrowReserveLiquidityAccounts {
                user_transfer_authority: *user,
                lending_market_authority,
                lending_market: decoded.lending_market,
                reserve: *reserve,
                reserve_liquidity_mint: decoded.liquidity.mint_pubkey,
                reserve_source_liquidity: decoded.liquidity.supply_vault,
                user_destination_liquidity: *user_destination_liquidity,
                reserve_liquidity_fee_receiver: decoded.liquidity.fee_vault,
                referrer_token_state: None,
                referrer_account: None,
                token_program,
            },
            amount,
        );

        let repay_ix = flash_repay_reserve_liquidity(
            FlashRepayReserveLiquidityAccounts {
                user_transfer_authority: *user,
                lending_market_authority,
                lending_market: decoded.lending_market,
                reserve: *reserve,
                reserve_liquidity_mint: decoded.liquidity.mint_pubkey,
                reserve_destination_liquidity: decoded.liquidity.supply_vault,
                user_source_liquidity: *repay_source_liquidity,
                reserve_liquidity_fee_receiver: decoded.liquidity.fee_vault,
                referrer_token_state: None,
                referrer_account: None,
                token_program,
            },
            amount,
            borrow_instruction_index,
        );

        Ok((borrow_ix, repay_ix))
    }

    fn required_accounts(&self, reserve: &Pubkey, view: &SnapshotView) -> ArbResult<Vec<Pubkey>> {
        let decoded = self.reserve_from_view(reserve, view)?;
        Ok(self.required_account_list(reserve, &decoded))
    }

    fn flash_fee_fraction(&self, reserve: &Pubkey, view: &SnapshotView) -> Option<(u64, u64)> {
        let decoded = self.reserve_from_view(reserve, view).ok()?;
        Self::flash_fee_fraction_for(&decoded, self.minimum_flash_loan_fee_sf)
    }

    fn flash_fee_minimum_raw(&self, reserve: &Pubkey, view: &SnapshotView) -> Option<u64> {
        let decoded = self.reserve_from_view(reserve, view).ok()?;
        Self::validate_flash_loanable(&decoded).ok()?;
        Some(if self.applied_flash_loan_fee_sf(&decoded) == 0 {
            0
        } else {
            1
        })
    }

    fn flash_loan_max_amount(&self, reserve: &Pubkey, view: &SnapshotView) -> Option<u64> {
        let decoded = self.reserve_from_view(reserve, view).ok()?;
        Self::validate_flash_loanable(&decoded).ok()?;
        Some(decoded.available_liquidity())
    }
}

const WSOL_MINT: Pubkey = Pubkey::from_str_const("So11111111111111111111111111111111111111112");

/// Loan-mint raw units per lamport from two Kamino reserve prices.
///
/// `market_price_sf` is a scaled fraction in one quote currency on both
/// reserves, so the scale cancels. `10^loan_decimals / 10^9` converts SOL
/// units into raw token units per lamport. WSOL is the identity `(1, 1)`.
/// A zero price, missing timestamp, zero protocol age bound, or timestamp
/// outside the stricter local/protocol freshness limit is rejected.
pub fn raw_units_per_lamport(
    wsol: &Reserve,
    loan: &Reserve,
    now_unix: i64,
    max_age_secs: u64,
) -> ArbResult<(u64, u64)> {
    if loan.liquidity.mint_pubkey == WSOL_MINT {
        return Ok((1, 1));
    }
    fresh_price(wsol, now_unix, max_age_secs)?;
    fresh_price(loan, now_unix, max_age_secs)?;
    market_price_ratio(
        wsol.market_price(),
        loan.market_price(),
        loan.mint_decimals(),
    )
}

/// Convert the ratio of two same-quote-currency market prices into raw
/// loan-mint units per lamport. Kept pure so decimal scaling is regression-tested.
fn market_price_ratio(sol_px: u128, token_px: u128, loan_decimals: u64) -> ArbResult<(u64, u64)> {
    if sol_px == 0 || token_px == 0 {
        return Err(ArbError::Protocol(
            "kamino reserve market price is zero".into(),
        ));
    }
    if loan_decimals > 18 {
        return Err(ArbError::Protocol(format!(
            "kamino mint decimals {loan_decimals} exceed 18"
        )));
    }
    let exponent = u32::try_from(loan_decimals).map_err(|_| MathError::NotU64)?;
    let ten_decimals = 10u128.pow(exponent);
    let num = sol_px
        .checked_mul(ten_decimals)
        .ok_or(MathError::MulOverflow)?;
    let den = token_px
        .checked_mul(1_000_000_000)
        .ok_or(MathError::MulOverflow)?;
    fit_ratio(num, den)
}

/// Match Kamino's saved-price age semantics, with an optional stricter local cap.
///
/// Kamino evaluates Clock.unix_timestamp.saturating_sub(market_price_last_updated_ts)
/// against the reserve's own max_age_price_seconds. A future oracle timestamp
/// therefore has age zero, not a negative age. A local cap of zero means
/// "use the protocol limit"; otherwise the stricter of the two limits applies.
pub fn reserve_market_price_is_fresh(
    price: u128,
    updated_at: u64,
    now_unix: i64,
    protocol_max_age_secs: u64,
    local_max_age_secs: u64,
) -> bool {
    if price == 0 || updated_at == 0 || now_unix < 0 || protocol_max_age_secs == 0 {
        return false;
    }
    let Ok(now) = u64::try_from(now_unix) else {
        return false;
    };
    let effective_max_age_secs = if local_max_age_secs == 0 {
        protocol_max_age_secs
    } else {
        protocol_max_age_secs.min(local_max_age_secs)
    };
    now.saturating_sub(updated_at) < effective_max_age_secs
}

/// Conservative local guard on top of Kamino's exact saturating-age behavior.
/// A future timestamp may be accepted by the on-chain arithmetic as age zero,
/// but is rejected by the scanner/executor as a clock or snapshot inconsistency.
pub fn reserve_market_price_is_locally_fresh(
    price: u128,
    updated_at: u64,
    now_unix: i64,
    protocol_max_age_secs: u64,
    local_max_age_secs: u64,
) -> bool {
    let Ok(now) = u64::try_from(now_unix) else {
        return false;
    };
    updated_at <= now
        && reserve_market_price_is_fresh(
            price,
            updated_at,
            now_unix,
            protocol_max_age_secs,
            local_max_age_secs,
        )
}

fn fresh_price(reserve: &Reserve, now_unix: i64, local_max_age_secs: u64) -> ArbResult<()> {
    let price = reserve.market_price();
    let updated_at = reserve.liquidity.market_price_last_updated_ts;
    let protocol_max_age_secs = reserve.config.token_info.max_age_price_seconds;
    if price == 0 {
        return Err(ArbError::Protocol(
            "kamino reserve market price is zero".into(),
        ));
    }
    if updated_at == 0 {
        return Err(ArbError::Protocol(
            "kamino reserve market price has no timestamp".into(),
        ));
    }
    if now_unix < 0 {
        return Err(ArbError::Protocol(
            "kamino snapshot unix timestamp is negative".into(),
        ));
    }
    if protocol_max_age_secs == 0 {
        return Err(ArbError::Protocol(
            "kamino reserve max_age_price_seconds is zero".into(),
        ));
    }
    let now = u64::try_from(now_unix)
        .map_err(|_| ArbError::Protocol("kamino snapshot unix timestamp is invalid".into()))?;
    if updated_at > now {
        return Err(ArbError::Protocol(format!(
            "kamino reserve market price timestamp is in the future by {}s",
            updated_at.saturating_sub(now)
        )));
    }

    let effective_max_age_secs = if local_max_age_secs == 0 {
        protocol_max_age_secs
    } else {
        protocol_max_age_secs.min(local_max_age_secs)
    };
    if !reserve_market_price_is_locally_fresh(
        price,
        updated_at,
        now_unix,
        protocol_max_age_secs,
        local_max_age_secs,
    ) {
        let age_secs = now.saturating_sub(updated_at);
        return Err(ArbError::Protocol(format!(
            "kamino reserve market price age {age_secs}s exceeds effective limit {effective_max_age_secs}s (protocol={}s, local_cap={}s)",
            protocol_max_age_secs, local_max_age_secs
        )));
    }
    Ok(())
}

fn fit_ratio(num: u128, den: u128) -> ArbResult<(u64, u64)> {
    if den == 0 {
        return Err(ArbError::Math(MathError::DivByZero));
    }
    if num == 0 {
        return Err(ArbError::Protocol(
            "kamino price ratio rounded to zero raw units per lamport".into(),
        ));
    }

    let divisor = gcd_u128(num, den);
    let reduced_num = num / divisor;
    let reduced_den = den / divisor;
    if let (Ok(num), Ok(den)) = (u64::try_from(reduced_num), u64::try_from(reduced_den)) {
        return Ok((num, den));
    }

    // Keep the public u64 ratio contract without rejecting valid large
    // Kamino prices. Approximate upward (never downward), using the largest
    // denominator that leaves room for the integer part. This can only add
    // less than one fraction unit per lamport to the modeled cost.
    let integer = reduced_num / reduced_den;
    let remainder = reduced_num % reduced_den;
    let integer = u64::try_from(integer).map_err(|_| MathError::NotU64)?;
    if remainder == 0 {
        return Ok((integer, 1));
    }
    if integer == u64::MAX {
        return Err(ArbError::Math(MathError::NotU64));
    }

    let scale = u128::from(u64::MAX) / (u128::from(integer) + 1);
    let scale = u64::try_from(scale).map_err(|_| MathError::NotU64)?;
    if scale == 0 {
        return Err(ArbError::Math(MathError::NotU64));
    }
    let fractional_num = ceil_fraction_scaled(remainder, reduced_den, scale);
    let scaled_num = u128::from(integer)
        .checked_mul(u128::from(scale))
        .and_then(|value| value.checked_add(u128::from(fractional_num)))
        .ok_or(MathError::MulOverflow)?;

    let divisor = gcd_u128(scaled_num, u128::from(scale));
    let num = u64::try_from(scaled_num / divisor).map_err(|_| MathError::NotU64)?;
    let den = u64::try_from(u128::from(scale) / divisor).map_err(|_| MathError::NotU64)?;
    Ok((num, den))
}

fn ceil_fraction_scaled(remainder: u128, denominator: u128, scale: u64) -> u64 {
    debug_assert!(remainder > 0 && remainder < denominator && scale > 0);
    let mut low = 0u64;
    let mut high = scale;
    while low < high {
        let middle = low + (high - low) / 2;
        match compare_positive_fractions(
            (u128::from(middle), u128::from(scale)),
            (remainder, denominator),
        ) {
            std::cmp::Ordering::Less => low = middle + 1,
            std::cmp::Ordering::Equal | std::cmp::Ordering::Greater => high = middle,
        }
    }
    low
}

fn compare_positive_fractions(
    (mut a_num, mut a_den): (u128, u128),
    (mut b_num, mut b_den): (u128, u128),
) -> std::cmp::Ordering {
    debug_assert!(a_den > 0 && b_den > 0);
    let mut reverse = false;
    loop {
        let ordering = (a_num / a_den).cmp(&(b_num / b_den));
        if ordering != std::cmp::Ordering::Equal {
            return if reverse {
                ordering.reverse()
            } else {
                ordering
            };
        }

        let a_remainder = a_num % a_den;
        let b_remainder = b_num % b_den;
        let ordering = match (a_remainder == 0, b_remainder == 0) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (false, false) => {
                a_num = a_den;
                a_den = a_remainder;
                b_num = b_den;
                b_den = b_remainder;
                reverse = !reverse;
                continue;
            }
        };
        return if reverse {
            ordering.reverse()
        } else {
            ordering
        };
    }
}

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let next = a % b;
        a = b;
        b = next;
    }
    a.max(1)
}

/// The kLend adapter is not a DEX: swaps are not supported.
impl DexAdapter for KaminoKlendAdapter {
    fn program_id(&self) -> Pubkey {
        self.program_id
    }

    fn pool_mints(&self, _pool: &Pubkey, _view: &SnapshotView) -> ArbResult<TokenPair> {
        Err(ArbError::Protocol(
            "kamino-klend is a flash-loan source, not a swap venue".into(),
        ))
    }

    fn discover_account_keys(
        &self,
        _pool: &Pubkey,
        _bootstrap: &SnapshotView,
        _swap_for_y: arb_types::SwapForY,
    ) -> ArbResult<arb_protocol_interface::DiscoveredKeys> {
        Err(ArbError::Protocol(
            "kamino-klend is a flash-loan source, not a swap venue".into(),
        ))
    }

    fn quote_exact_in(
        &self,
        _pool: &Pubkey,
        _view: &SnapshotView,
        _amount_in: u64,
        _swap_for_y: SwapForY,
    ) -> ArbResult<ProtocolQuote> {
        Err(ArbError::Protocol(
            "kamino-klend is a flash-loan source, not a swap venue".into(),
        ))
    }

    fn build_swap_instruction(
        &self,
        _pool: &Pubkey,
        _view: &SnapshotView,
        _quote: &ProtocolQuote,
        _min_amount_out: u64,
        _user: &Pubkey,
        _user_token_in: &Pubkey,
        _user_token_out: &Pubkey,
    ) -> ArbResult<Instruction> {
        Err(ArbError::Protocol(
            "kamino-klend is a flash-loan source, not a swap venue".into(),
        ))
    }
}

#[cfg(test)]
mod ratio_tests {
    use super::{
        compare_positive_fractions, fit_ratio, market_price_ratio, reserve_market_price_is_fresh,
        reserve_market_price_is_locally_fresh,
    };

    #[test]
    fn reserve_price_freshness_matches_kamino_saturating_age_and_protocol_cap() {
        let now = 1_700_000_100i64;

        assert!(reserve_market_price_is_fresh(
            1_000,
            (now - 29) as u64,
            now,
            60,
            30
        ));
        assert!(!reserve_market_price_is_fresh(
            1_000,
            (now - 30) as u64,
            now,
            60,
            30
        ));
        assert!(!reserve_market_price_is_fresh(
            1_000,
            (now - 10) as u64,
            now,
            10,
            30
        ));
        assert!(reserve_market_price_is_fresh(
            1_000,
            (now + 1) as u64,
            now,
            60,
            30
        ));
        assert!(reserve_market_price_is_fresh(
            1_000,
            (now - 59) as u64,
            now,
            60,
            0
        ));
        assert!(!reserve_market_price_is_fresh(
            1_000,
            (now - 60) as u64,
            now,
            60,
            0
        ));
        assert!(!reserve_market_price_is_fresh(
            0,
            (now - 1) as u64,
            now,
            60,
            30
        ));
        assert!(!reserve_market_price_is_fresh(1_000, 0, now, 60, 30));
        assert!(!reserve_market_price_is_fresh(
            1_000, now as u64, -1, 60, 30
        ));
        assert!(!reserve_market_price_is_fresh(
            1_000, now as u64, now, 0, 30
        ));
    }

    #[test]
    fn local_price_guard_rejects_future_timestamps_without_changing_protocol_parity() {
        let now = 1_700_000_100i64;
        let future = (now + 1) as u64;

        assert!(
            reserve_market_price_is_fresh(1_000, future, now, 60, 30),
            "protocol parity keeps Kamino's saturating-sub age semantics"
        );
        assert!(
            !reserve_market_price_is_locally_fresh(1_000, future, now, 60, 30),
            "local scanner/executor must reject a future oracle timestamp"
        );
        assert!(reserve_market_price_is_locally_fresh(
            1_000,
            (now - 1) as u64,
            now,
            60,
            30
        ));
    }

    #[test]
    fn fit_ratio_preserves_small_exact_fractions() {
        assert_eq!(fit_ratio(3, 10).unwrap(), (3, 10));
        assert_eq!(fit_ratio(15, 5).unwrap(), (3, 1));
    }

    #[test]
    fn fit_ratio_compresses_large_terms_with_a_conservative_ceiling() {
        let numerator = (1u128 << 100) + 12_345;
        let denominator = (1u128 << 101) + 23_457;
        let (compressed_num, compressed_den) = fit_ratio(numerator, denominator).unwrap();

        assert!(compressed_num > 0);
        assert!(compressed_den > 0);
        assert!(
            compare_positive_fractions(
                (u128::from(compressed_num), u128::from(compressed_den)),
                (numerator, denominator),
            ) != std::cmp::Ordering::Less,
            "compressed ratio must never understate the Kamino fee valuation"
        );
    }

    #[test]
    fn fit_ratio_rejects_zero_and_unrepresentable_integer_parts() {
        assert!(fit_ratio(0, 1).is_err());
        assert!(fit_ratio(u128::from(u64::MAX) + 1, 1).is_err());
    }
    #[test]
    fn wsol_usdc_price_conversion_respects_six_decimal_raw_units() {
        // SOL=$200, USDC=$1: one lamport is 0.2 USDC raw units.
        assert_eq!(market_price_ratio(200, 1, 6).unwrap(), (1, 5));

        // SOL=$2,000, USDC=$1: one lamport is 2 USDC raw units.
        assert_eq!(market_price_ratio(2_000, 1, 6).unwrap(), (2, 1));

        // Equal USD prices with 9-decimal loan token produce WSOL-like scale.
        assert_eq!(market_price_ratio(1, 1, 9).unwrap(), (1, 1));
    }

    #[test]
    fn market_price_conversion_rejects_zero_prices_and_excess_decimals() {
        assert!(market_price_ratio(0, 1, 6).is_err());
        assert!(market_price_ratio(1, 0, 6).is_err());
        assert!(market_price_ratio(1, 1, 19).is_err());
    }

    #[test]
    fn flash_loan_terms_rejects_nonzero_token2022_transfer_fee_mint() {
        use super::*;
        use arb_types::{ClockContext, ProviderId, Slot, UnixTimestampNs, WriteVersion};
        use solana_program_pack::Pack;
        use spl_token_2022::extension::{
            transfer_fee::{TransferFee, TransferFeeConfig},
            BaseStateWithExtensionsMut, ExtensionType, StateWithExtensionsMut,
        };
        use spl_token_2022::state::AccountState;
        use std::collections::HashMap;
        use std::sync::Arc;

        let adapter = KaminoKlendAdapter::mainnet(10);
        let reserve_key = Pubkey::new_unique();
        let market_key = Pubkey::new_unique();
        let mint_key = Pubkey::new_unique();
        let supply_vault = Pubkey::new_unique();
        let fee_vault = Pubkey::new_unique();
        let (market_authority, _) =
            pda::lending_market_authority(&adapter.program_id(), &market_key);

        let mut reserve: Reserve = bytemuck::Zeroable::zeroed();
        reserve.lending_market = market_key;
        reserve.liquidity.mint_pubkey = mint_key;
        reserve.liquidity.supply_vault = supply_vault;
        reserve.liquidity.fee_vault = fee_vault;
        reserve.liquidity.token_program = spl_token_2022::ID;
        reserve.liquidity.total_available_amount = 1_000_000_000;
        reserve.config.status = RESERVE_STATUS_ACTIVE;

        let mut reserve_bytes = vec![0u8; 8 + std::mem::size_of::<Reserve>()];
        reserve_bytes[..8].copy_from_slice(&[43, 242, 204, 202, 26, 247, 59, 127]);
        let reserve_raw = bytemuck::bytes_of(&reserve);
        reserve_bytes[8..8 + reserve_raw.len()].copy_from_slice(reserve_raw);

        let mint_len =
            ExtensionType::try_calculate_account_len::<Mint>(&[ExtensionType::TransferFeeConfig])
                .expect("mint len");
        let mut mint_bytes = vec![0u8; mint_len];
        {
            let mut state = StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut mint_bytes)
                .expect("mint");
            state.base.is_initialized = true;
            state.base.decimals = 6;
            state.pack_base();
            state.init_account_type().expect("type");
            let cfg = state
                .init_extension::<TransferFeeConfig>(true)
                .expect("fee cfg");
            let active_fee = TransferFee {
                epoch: 0.into(),
                maximum_fee: 100_000.into(),
                transfer_fee_basis_points: 100.into(),
            };
            cfg.older_transfer_fee = active_fee;
            cfg.newer_transfer_fee = active_fee;
        }

        let mut vault_bytes = vec![0u8; TokenAccountState::LEN];
        TokenAccountState {
            mint: mint_key,
            owner: market_authority,
            amount: 1_000_000_000,
            state: AccountState::Initialized,
            ..TokenAccountState::default()
        }
        .pack_into_slice(&mut vault_bytes);

        let pid = ProviderId::new("test");
        let mut entries = HashMap::new();
        let snap = |pubkey: Pubkey, owner: Pubkey, data: Vec<u8>| AccountSnapshot {
            pubkey,
            owner,
            data: Arc::from(data),
            slot: Slot(10),
            write_version: WriteVersion(1),
            provider: pid.clone(),
            received_at_ns: UnixTimestampNs(0),
        };
        entries.insert(
            reserve_key,
            snap(reserve_key, adapter.program_id(), reserve_bytes),
        );
        entries.insert(
            market_key,
            snap(market_key, adapter.program_id(), vec![0u8; 64]),
        );
        entries.insert(mint_key, snap(mint_key, spl_token_2022::ID, mint_bytes));
        entries.insert(
            supply_vault,
            snap(supply_vault, spl_token_2022::ID, vault_bytes.clone()),
        );
        entries.insert(fee_vault, snap(fee_vault, spl_token_2022::ID, vault_bytes));

        let view = SnapshotView::new(
            ClockContext {
                slot: Slot(10),
                epoch: 1,
                unix_timestamp: 1_700_000_000,
            },
            entries,
        );

        let err = adapter
            .flash_loan_terms(&reserve_key, &view, 1_000_000)
            .unwrap_err();
        assert!(
            err.to_string().contains("non-zero Token-2022 transfer fee"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn klend_rejects_seizable_mints_unrevoked_hooks_and_frozen_default_accounts() {
        use super::*;
        use arb_types::{ProviderId, Slot, UnixTimestampNs, WriteVersion};
        use spl_token_2022::extension::{
            default_account_state::DefaultAccountState, permanent_delegate::PermanentDelegate,
            transfer_hook::TransferHook, BaseStateWithExtensionsMut, ExtensionType,
            StateWithExtensionsMut,
        };
        use std::sync::Arc;

        fn mint_snapshot(
            extension_type: ExtensionType,
            delegate: Option<Pubkey>,
            hook_authority: Option<Pubkey>,
            hook_program_id: Option<Pubkey>,
            default_state: Option<u8>,
        ) -> AccountSnapshot {
            let len = ExtensionType::try_calculate_account_len::<Mint>(&[extension_type])
                .expect("mint extension length");
            let mut data = vec![0u8; len];
            {
                let mut state = StateWithExtensionsMut::<Mint>::unpack_uninitialized(&mut data)
                    .expect("uninitialized Token-2022 mint");
                state.base.is_initialized = true;
                state.base.decimals = 6;
                state.pack_base();
                state.init_account_type().expect("account type");
                match extension_type {
                    ExtensionType::PermanentDelegate => {
                        let extension = state
                            .init_extension::<PermanentDelegate>(true)
                            .expect("permanent delegate");
                        extension.delegate = delegate.try_into().expect("optional delegate");
                    }
                    ExtensionType::TransferHook => {
                        let extension = state
                            .init_extension::<TransferHook>(true)
                            .expect("transfer hook");
                        extension.authority =
                            hook_authority.try_into().expect("optional hook authority");
                        extension.program_id =
                            hook_program_id.try_into().expect("optional hook program");
                    }
                    ExtensionType::DefaultAccountState => {
                        let extension = state
                            .init_extension::<DefaultAccountState>(true)
                            .expect("default account state");
                        extension.state = default_state.expect("default state provided");
                    }
                    _ => panic!("unsupported test extension"),
                }
            }
            AccountSnapshot {
                pubkey: Pubkey::new_unique(),
                owner: spl_token_2022::ID,
                data: Arc::from(data),
                slot: Slot(10),
                write_version: WriteVersion(1),
                provider: ProviderId::new("test"),
                received_at_ns: UnixTimestampNs(0),
            }
        }

        let permanent_delegate = mint_snapshot(
            ExtensionType::PermanentDelegate,
            Some(Pubkey::new_unique()),
            None,
            None,
            None,
        );
        let permanent_error =
            KaminoKlendAdapter::validate_liquidity_mint_extensions(&permanent_delegate)
                .expect_err("permanent delegate is externally seizeable");
        assert!(permanent_error.to_string().contains("permanent delegate"));

        let revoked_hook = mint_snapshot(ExtensionType::TransferHook, None, None, None, None);
        assert!(KaminoKlendAdapter::validate_liquidity_mint_extensions(&revoked_hook).is_ok());

        let authority_only_hook = mint_snapshot(
            ExtensionType::TransferHook,
            None,
            Some(Pubkey::new_unique()),
            None,
            None,
        );
        let hook_error =
            KaminoKlendAdapter::validate_liquidity_mint_extensions(&authority_only_hook)
                .expect_err("hook authority can still activate a hook program");
        assert!(hook_error.to_string().contains("still-authorized"));

        let frozen_default = mint_snapshot(
            ExtensionType::DefaultAccountState,
            None,
            None,
            None,
            Some(spl_token_2022::state::AccountState::Frozen as u8),
        );
        let frozen_error = KaminoKlendAdapter::validate_liquidity_mint_extensions(&frozen_default)
            .expect_err("new flash-borrow ATA would be frozen");
        assert!(frozen_error.to_string().contains("cannot be safely thawed"));

        let initialized_default = mint_snapshot(
            ExtensionType::DefaultAccountState,
            None,
            None,
            None,
            Some(spl_token_2022::state::AccountState::Initialized as u8),
        );
        assert!(
            KaminoKlendAdapter::validate_liquidity_mint_extensions(&initialized_default).is_ok()
        );
    }
}
