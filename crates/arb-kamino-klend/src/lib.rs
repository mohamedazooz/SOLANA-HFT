//! Kamino kLend flash-loan adapter.
//!
//! Invariants (docs/04, docs/07, AGENTS.md):
//! - Fee math replicates the on-chain `ReserveFees::calculate_fees` for the
//!   exact path this adapter exercises (exclusive calculation, no referrer),
//!   using the official `klend-interface` `Fraction` (U68F60) — bit-identical
//!   to the program's own arithmetic.
//! - Reserves with `flash_loan_fee_sf == u64::MAX` (flash loans disabled),
//!   emergency mode, non-active status, or insufficient available liquidity
//!   are rejected explicitly — never silently assumed tradable.
//! - The adapter is pure: only [`SnapshotView`] inputs, no RPC.
//! - Instruction building is guarded by quote-time provenance digests.

use arb_errors::{ArbError, ArbResult, DecodeError, FlashLoanError, MathError};
use arb_protocol_interface::{DexAdapter, FlashLoanSource, FlashLoanTerms, ProtocolQuote};
use arb_types::{now_unix_ns, AccountSnapshot, QuoteProvenance, SnapshotView, SwapForY, TokenPair};
use fixed::types::U68F60 as Fraction;
use klend_interface::instructions::flash::{
    flash_borrow_reserve_liquidity, flash_repay_reserve_liquidity,
    FlashBorrowReserveLiquidityAccounts, FlashRepayReserveLiquidityAccounts,
};
use klend_interface::pda::{self, ReservePdas};
use klend_interface::state::{from_account_data, Reserve};
use klend_interface::KLEND_PROGRAM_ID;
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;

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
}

impl KaminoKlendAdapter {
    pub fn program_id(&self) -> Pubkey {
        self.program_id
    }

    /// KLend program address (identical on mainnet and devnet).
    pub fn devnet_program_id() -> Pubkey {
        KLEND_PROGRAM_ID
    }

    pub fn new(program_id: Pubkey, max_slot_skew: u64) -> Self {
        Self {
            program_id,
            max_slot_skew,
        }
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
        // The liquidity token program must be Tokenkeg or Token-2022.
        if reserve.liquidity.token_program != spl_token::ID
            && reserve.liquidity.token_program != spl_token_2022::ID
        {
            return Err(ArbError::Protocol(format!(
                "reserve liquidity token program {} is not spl_token or spl_token_2022",
                reserve.liquidity.token_program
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
        ]
    }

    /// Replicate the on-chain flash-loan fee math for the exact path used:
    /// `FeeCalculation::Exclusive`, no referrer.
    ///
    /// Returns the origination fee (all of it protocol fee; referral fee is 0
    /// without a referrer account).
    fn calculate_origination_fee(reserve: &Reserve, amount: u64) -> ArbResult<u64> {
        let flash_loan_fee_sf = u128::from(reserve.config.fees.flash_loan_fee_sf);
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
    /// flash-loanable at 0% fee, and `None` when disabled/inactive/emergency.
    fn flash_fee_fraction_for(reserve: &Reserve) -> Option<(u64, u64)> {
        Self::validate_flash_loanable(reserve).ok()?;
        let sf = reserve.config.fees.flash_loan_fee_sf;
        Some((sf, 1u64 << 60))
    }

    fn validate_reserve_vault_pdas(
        program_id: &Pubkey,
        reserve_key: &Pubkey,
        decoded: &Reserve,
    ) -> ArbResult<()> {
        let pdas = ReservePdas::derive(program_id, reserve_key);
        if pdas.liquidity_supply_vault != decoded.liquidity.supply_vault {
            return Err(ArbError::Protocol(format!(
                "reserve {reserve_key} supply vault {} does not match derived PDA {}",
                decoded.liquidity.supply_vault, pdas.liquidity_supply_vault
            )));
        }
        if pdas.fee_vault != decoded.liquidity.fee_vault {
            return Err(ArbError::Protocol(format!(
                "reserve {reserve_key} fee vault {} does not match derived PDA {}",
                decoded.liquidity.fee_vault, pdas.fee_vault
            )));
        }
        if pdas.collateral_mint != decoded.collateral.mint_pubkey {
            return Err(ArbError::Protocol(format!(
                "reserve {reserve_key} collateral mint {} does not match derived PDA {}",
                decoded.collateral.mint_pubkey, pdas.collateral_mint
            )));
        }
        if pdas.collateral_supply_vault != decoded.collateral.supply_vault {
            return Err(ArbError::Protocol(format!(
                "reserve {reserve_key} collateral supply vault {} does not match derived PDA {}",
                decoded.collateral.supply_vault, pdas.collateral_supply_vault
            )));
        }
        Ok(())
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
        Self::validate_reserve_vault_pdas(&self.program_id, reserve, &decoded)?;
        Self::validate_flash_loanable(&decoded)?;

        let available = decoded.available_liquidity();
        if available < amount {
            return Err(ArbError::FlashLoan(FlashLoanError::InsufficientLiquidity {
                need: amount,
                have: available,
            }));
        }

        let origination_fee = Self::calculate_origination_fee(&decoded, amount)?;
        let snapshot_refs: Vec<&AccountSnapshot> = self
            .required_account_list(reserve, &decoded)
            .iter()
            .map(|key| view.require(key))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(FlashLoanTerms {
            principal: amount,
            repay_amount: amount,
            origination_fee,
            mint: decoded.liquidity.mint_pubkey,
            required_accounts: self.required_account_list(reserve, &decoded),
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
        Self::validate_reserve_vault_pdas(&self.program_id, reserve, &decoded)?;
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

        let pdas = ReservePdas::derive(&self.program_id, reserve);
        if pdas.liquidity_supply_vault != decoded.liquidity.supply_vault
            || pdas.fee_vault != decoded.liquidity.fee_vault
        {
            return Err(ArbError::Protocol(
                "flash-loan reserve vault pubkeys do not match derived PDAs".into(),
            ));
        }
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
                token_program: decoded.liquidity.token_program,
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
                token_program: decoded.liquidity.token_program,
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
        Self::flash_fee_fraction_for(&decoded)
    }
}

const WSOL_MINT: Pubkey = Pubkey::from_str_const("So11111111111111111111111111111111111111112");

/// Loan-mint raw units per lamport from two Kamino reserve prices.
///
/// `market_price_sf` is a scaled fraction in one quote currency on both
/// reserves, so the scale cancels. `10^loan_decimals / 10^9` converts SOL
/// units into raw token units per lamport. WSOL is the identity `(1, 1)`.
/// A zero price or a timestamp older than `max_age_secs` is rejected.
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
    let sol_px = wsol.market_price();
    let token_px = loan.market_price();
    if sol_px == 0 || token_px == 0 {
        return Err(ArbError::Protocol(
            "kamino reserve market price is zero".into(),
        ));
    }
    let decimals = loan.mint_decimals();
    if decimals > 18 {
        return Err(ArbError::Protocol(format!(
            "kamino mint decimals {decimals} exceed 18"
        )));
    }
    let ten_decimals = 10u128.pow(u32::try_from(decimals).unwrap_or(18));
    let num = sol_px
        .checked_mul(ten_decimals)
        .ok_or(MathError::MulOverflow)?;
    let den = token_px
        .checked_mul(1_000_000_000)
        .ok_or(MathError::MulOverflow)?;
    fit_ratio(num, den)
}

fn fresh_price(reserve: &Reserve, now_unix: i64, max_age_secs: u64) -> ArbResult<()> {
    let updated = i64::try_from(reserve.liquidity.market_price_last_updated_ts).unwrap_or(0);
    if updated <= 0 {
        return Err(ArbError::Protocol(
            "kamino reserve market price has no timestamp".into(),
        ));
    }
    if max_age_secs > 0 {
        let age = now_unix.saturating_sub(updated);
        if age < 0 || u64::try_from(age).unwrap_or(u64::MAX) > max_age_secs {
            return Err(ArbError::Protocol(format!(
                "kamino reserve market price is {age}s old"
            )));
        }
    }
    Ok(())
}

fn fit_ratio(num: u128, den: u128) -> ArbResult<(u64, u64)> {
    if den == 0 {
        return Err(ArbError::Math(MathError::DivByZero));
    }
    let g = gcd_u128(num, den);
    let num = num / g;
    let den = den / g;
    let num = u64::try_from(num).map_err(|_| MathError::NotU64)?;
    let den = u64::try_from(den).map_err(|_| MathError::NotU64)?;
    if num == 0 {
        return Err(ArbError::Protocol(
            "kamino price ratio rounded to zero raw units per lamport".into(),
        ));
    }
    Ok((num, den))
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
