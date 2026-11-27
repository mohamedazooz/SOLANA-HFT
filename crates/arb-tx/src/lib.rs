//! Flash-loan arbitrage transaction composition (docs/05).
//!
//! Canonical order:
//! `0: SetComputeUnitLimit, 1: SetComputeUnitPrice, [2: tip transfer],
//! borrow, swap A, swap B, repay` with the borrow/repay sharing the
//! `borrow_index` recorded at composition time.
//!
//! Hard guarantees:
//! - The composed priority fee, network fee and tip reconcile exactly with the
//!   plan's cost ledger; any mismatch is a typed rejection, never a silent
//!   underestimate.
//! - `min_amount_out` of the closing leg must cover the total repayment;
//!   anything lower would fail on-chain at repay time and is rejected here.
//! - The sealed v0 message is size-checked against the configured cap
//!   (Solana packet limit 1232) before it can be signed.

use arb_errors::{ArbError, ArbResult, TransactionError};
use arb_protocol_interface::{DexAdapter, FlashLoanSource};
use arb_strategy::ArbPlan;
use arb_types::SnapshotView;
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;
use solana_system_interface::instruction as system_instruction;
use solana_sdk::{
    address_lookup_table::AddressLookupTableAccount,
    compute_budget::ComputeBudgetInstruction,
    hash::Hash,
    message::{v0, VersionedMessage},
};

/// Network base fee per signature (lamports), pinned to current mainnet policy.
pub const BASE_FEE_LAMPORTS_PER_SIGNATURE: u64 = 5_000;

/// Hard limits applied at composition time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxConstraints {
    /// Compute-unit limit submitted with the transaction.
    pub compute_unit_limit: u32,
    /// Compute-unit price (micro-lamports per CU) to submit.
    pub compute_unit_price_micro_lamports: u64,
    /// Cap on the compute-unit price.
    pub max_compute_unit_price: u64,
    /// Serialized-message size cap.
    pub max_message_size: usize,
    /// Cap on the validator tip.
    pub max_tip_lamports: u64,
}

/// Trader token accounts used by both swap legs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlashArbAccounts {
    /// Fee payer and swap authority.
    pub user: Pubkey,
    /// User's loan-mint token account: receives the flash-borrow principal,
    /// feeds leg A, receives leg B output, and repays the loan.
    pub user_loan_ata: Pubkey,
    /// User's mid-mint token account: receives leg A output, feeds leg B.
    pub user_mid_ata: Pubkey,
}

/// Optional validator tip transfer included in the transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TipTransfer {
    pub tip_account: Pubkey,
    pub lamports: u64,
}

/// Fully composed instruction list plus the fee numbers it commits to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposedFlashArb {
    pub instructions: Vec<Instruction>,
    /// Position of the flash-borrow instruction (and of the matching repay's
    /// borrow-index argument).
    pub borrow_index: u8,
    pub compute_unit_limit: u32,
    pub compute_unit_price_micro_lamports: u64,
    pub tip_lamports: u64,
    pub network_fee_lamports: u64,
}

impl ComposedFlashArb {
    /// Priority fee in lamports, ceiling-rounded from price x CU limit.
    pub fn priority_fee_lamports(&self) -> ArbResult<u64> {
        let product = u128::from(self.compute_unit_price_micro_lamports)
            .checked_mul(u128::from(self.compute_unit_limit))
            .ok_or(ArbError::from(arb_errors::MathError::MulOverflow))?;
        let lamports = arb_math::mul_div_ceil(product, 1, 1_000_000)?;
        u64::try_from(lamports).map_err(|_| ArbError::from(arb_errors::MathError::NotU64))
    }

    /// Total external lamport cost committed by this composition.
    pub fn total_cost_lamports(&self) -> ArbResult<u64> {
        arb_math::checked_add(
            arb_math::checked_add(
                self.network_fee_lamports,
                self.priority_fee_lamports()?,
            )?,
            self.tip_lamports,
        )
        .map_err(ArbError::from)
    }
}

/// Compose the full flash-loan arbitrage transaction from an evaluated plan.
/// The view must be the same one the plan was computed from (adapters enforce
/// digest parity internally); fees are reconciled against `plan.cost_lamports`.
#[allow(clippy::too_many_arguments)]
pub fn compose_flash_arb(
    flash: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    plan: &ArbPlan,
    accounts: &FlashArbAccounts,
    constraints: &TxConstraints,
    tip: Option<TipTransfer>,
    min_amount_out_a: u64,
    min_amount_out_b: u64,
) -> ArbResult<ComposedFlashArb> {
    if constraints.compute_unit_limit == 0 {
        return Err(ArbError::Transaction(
            TransactionError::ComputeBudget {
                cu: 0,
                max: constraints.compute_unit_limit,
            },
        ));
    }
    if constraints.compute_unit_price_micro_lamports > constraints.max_compute_unit_price {
        return Err(ArbError::Risk(arb_errors::RiskRejection::PriorityFeeCap {
            requested: constraints.compute_unit_price_micro_lamports,
            cap: constraints.max_compute_unit_price,
        }));
    }
    if let Some(t) = &tip {
        if t.lamports > constraints.max_tip_lamports {
            return Err(ArbError::Risk(arb_errors::RiskRejection::UnknownFeeInput(
                format!(
                    "tip {} exceeds cap {}",
                    t.lamports, constraints.max_tip_lamports
                ),
            )));
        }
        if t.lamports == 0 {
            return Err(ArbError::Protocol(
                "tip transfer present but zero lamports".into(),
            ));
        }
    }
    if min_amount_out_b < plan.total_repayment {
        return Err(ArbError::Risk(
            arb_errors::RiskRejection::TransactionConstraints(format!(
                "closing-leg min out {} does not cover total repayment {}",
                min_amount_out_b, plan.total_repayment
            )),
        ));
    }

    let network_fee_lamports = BASE_FEE_LAMPORTS_PER_SIGNATURE;

    let mut instructions = Vec::with_capacity(7);
    instructions.push(ComputeBudgetInstruction::set_compute_unit_limit(
        constraints.compute_unit_limit,
    ));
    instructions.push(ComputeBudgetInstruction::set_compute_unit_price(
        constraints.compute_unit_price_micro_lamports,
    ));
    if let Some(t) = &tip {
        instructions.push(system_instruction::transfer(
            &accounts.user,
            &t.tip_account,
            t.lamports,
        ));
    }

    let borrow_index = u8::try_from(instructions.len())
        .map_err(|_| ArbError::Transaction(TransactionError::TooManyAccounts { max: 256 }))?;

    let (borrow_ix, repay_ix) = flash.build_flash_instructions(
        &plan.loop_def.flash_reserve,
        view,
        &plan.flash_terms,
        &accounts.user,
        &accounts.user_loan_ata,
        &accounts.user_loan_ata,
        borrow_index,
    )?;

    let swap_a = dex.build_swap_instruction(
        &plan.loop_def.pool_a,
        view,
        &plan.leg_a,
        min_amount_out_a,
        &accounts.user,
        &accounts.user_loan_ata,
        &accounts.user_mid_ata,
    )?;
    let swap_b = dex.build_swap_instruction(
        &plan.loop_def.pool_b,
        view,
        &plan.leg_b,
        min_amount_out_b,
        &accounts.user,
        &accounts.user_mid_ata,
        &accounts.user_loan_ata,
    )?;

    instructions.push(borrow_ix);
    instructions.push(swap_a);
    instructions.push(swap_b);
    instructions.push(repay_ix);

    let composed = ComposedFlashArb {
        instructions,
        borrow_index,
        compute_unit_limit: constraints.compute_unit_limit,
        compute_unit_price_micro_lamports: constraints.compute_unit_price_micro_lamports,
        tip_lamports: tip.map(|t| t.lamports).unwrap_or(0),
        network_fee_lamports,
    };

    let committed_cost = plan.cost_lamports;
    let composed_cost = composed.total_cost_lamports()?;
    if composed_cost != committed_cost {
        return Err(ArbError::Risk(
            arb_errors::RiskRejection::TransactionConstraints(format!(
                "composed cost {composed_cost} lamports does not match plan cost {committed_cost}"
            )),
        ));
    }

    Ok(composed)
}

/// Compile the instruction list into a v0 message (with optional lookup
/// tables), blockhash included, and enforce the size and key-count caps.
pub fn seal_message(
    payer: &Pubkey,
    instructions: &[Instruction],
    lookup_tables: &[AddressLookupTableAccount],
    blockhash: Hash,
    max_message_size: usize,
) -> ArbResult<VersionedMessage> {
    let message = v0::Message::try_compile(payer, instructions, lookup_tables, blockhash)
        .map_err(|e| ArbError::Transaction(TransactionError::Compile(e.to_string())))?;

    let static_keys = message.account_keys.len();
    if static_keys > 256 {
        return Err(ArbError::Transaction(TransactionError::TooManyAccounts {
            max: 256,
        }));
    }

    let versioned = VersionedMessage::V0(message);
    let size = versioned.serialize().len();
    if size > max_message_size {
        return Err(ArbError::Transaction(TransactionError::TooLarge {
            size,
            max: max_message_size,
        }));
    }
    Ok(versioned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn priority_fee_rounds_up_to_lamports() {
        let composed = ComposedFlashArb {
            instructions: vec![],
            borrow_index: 2,
            compute_unit_limit: 1_400_000,
            compute_unit_price_micro_lamports: 1,
            tip_lamports: 0,
            network_fee_lamports: 5_000,
        };
        assert_eq!(composed.priority_fee_lamports().unwrap(), 2);
        assert_eq!(composed.total_cost_lamports().unwrap(), 5_002);
    }

    #[test]
    fn zero_price_yields_zero_priority_fee() {
        let composed = ComposedFlashArb {
            instructions: vec![],
            borrow_index: 2,
            compute_unit_limit: 200_000,
            compute_unit_price_micro_lamports: 0,
            tip_lamports: 0,
            network_fee_lamports: 5_000,
        };
        assert_eq!(composed.priority_fee_lamports().unwrap(), 0);
        assert_eq!(composed.total_cost_lamports().unwrap(), 5_000);
    }
}
