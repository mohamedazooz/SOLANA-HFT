//! Discovery funnel stages and inspectable profit breakdown (integer-only).

use serde::{Deserialize, Serialize};
use solana_pubkey::Pubkey;

/// Terminal stage reached for one loop evaluation in a cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpportunityStage {
    /// A candidate route was discovered for this evaluation.
    Discovered,
    /// All account state needed to quote the route was present and valid.
    StateValid,
    /// The route was rejected by a marginal (pre-quote or spot) screen.
    MarginalRejected,
    /// Exact quotes were obtained for every leg of the route.
    QuoteValid,
    /// Net profit was calculated from the quotes and the full cost ledger.
    ProfitCalculated,
    /// Calculated net profit met the minimum required profit.
    Profitable,
    /// The candidate passed risk/policy checks.
    RiskApproved,
    /// The candidate is eligible to be built into a transaction.
    ExecutionEligible,
    /// The built transaction passed simulation.
    SimulationValidated,
    /// Submission of the transaction was authorized.
    SubmissionAuthorized,
}

/// Complete profit accounting row for logs, audit JSONL, and regression tests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfitBreakdown {
    /// Mint of the borrowed/input token every raw amount is denominated in (except lamport fees).
    pub input_mint: Pubkey,
    /// Input (flash-loan) amount, in raw units of `input_mint`.
    pub input_amount: u64,
    /// Output amount of the first swap leg, in raw units of its output mint.
    pub swap1_output: u64,
    /// Fee charged by the first swap leg.
    pub swap1_fee: u64,
    /// Output amount of the second swap leg, in raw units of `input_mint`.
    pub swap2_output: u64,
    /// Fee charged by the second swap leg.
    pub swap2_fee: u64,
    /// Flash-loan principal borrowed (equal to `input_amount` for a closed cycle).
    pub flash_principal: u64,
    /// Flash-loan origination/referrer fees charged on the principal.
    pub flash_fee: u64,
    /// Base network fee, in lamports.
    pub network_fee_lamports: u64,
    /// Priority fee, in lamports.
    pub priority_fee_lamports: u64,
    /// Jito tip, in lamports.
    pub tip_lamports: u64,
    /// Gross profit before external costs, in raw units of `input_mint`.
    pub gross_profit_raw: i128,
    /// Total external cost recorded for this row, as supplied by the caller via
    /// `ProfitBreakdown::from_plan_parts` and widened to `i128`.
    pub total_external_cost_loan_raw: i128,
    /// Net profit after all counted costs, in raw units of `input_mint`.
    pub net_profit_raw: i128,
    /// Minimum net profit required for the candidate to be considered profitable, in raw units of `input_mint`.
    pub min_required_profit_raw: i128,
    /// Slot at which the underlying quotes were computed.
    pub quote_slot: u64,
    /// Human-readable outcome label for this evaluation (e.g. `"profitable"`).
    pub decision: String,
    /// Rejection reason when the candidate was not accepted, if any.
    pub rejection_reason: Option<String>,
}

impl ProfitBreakdown {
    /// Builds a breakdown from already-computed plan parts (leg outputs/fees, flash and
    /// lamport costs, gross/net profit and the decision label) without re-deriving any of them.
    /// `cost_lamports` is stored verbatim (widened to `i128`) as `total_external_cost_loan_raw`.
    #[allow(clippy::too_many_arguments)]
    pub fn from_plan_parts(
        loan_mint: Pubkey,
        loan_amount: u64,
        leg_a_out: u64,
        leg_a_fee: u64,
        leg_b_out: u64,
        leg_b_fee: u64,
        flash_principal: u64,
        flash_fee: u64,
        network_fee_lamports: u64,
        priority_fee_lamports: u64,
        tip_lamports: u64,
        gross_profit_raw: i128,
        cost_lamports: u64,
        net_profit_raw: i128,
        min_required_profit_raw: i128,
        quote_slot: u64,
        decision: impl Into<String>,
        rejection_reason: Option<String>,
    ) -> Self {
        let total_external = i128::from(cost_lamports);
        Self {
            input_mint: loan_mint,
            input_amount: loan_amount,
            swap1_output: leg_a_out,
            swap1_fee: leg_a_fee,
            swap2_output: leg_b_out,
            swap2_fee: leg_b_fee,
            flash_principal,
            flash_fee,
            network_fee_lamports,
            priority_fee_lamports,
            tip_lamports,
            gross_profit_raw,
            total_external_cost_loan_raw: total_external,
            net_profit_raw,
            min_required_profit_raw,
            quote_slot,
            decision: decision.into(),
            rejection_reason,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use solana_pubkey::Pubkey;

    #[test]
    fn breakdown_preserves_integer_net_profit() {
        let mint = Pubkey::new_unique();
        let row = ProfitBreakdown::from_plan_parts(
            mint,
            1_000_000,
            900_000,
            1_000,
            950_000,
            500,
            1_000_000,
            2,
            5_000,
            10_000,
            1_000,
            40_000,
            15_000,
            25_000,
            1_000,
            42,
            "profitable",
            None,
        );
        assert_eq!(row.net_profit_raw, 25_000);
        assert_eq!(row.gross_profit_raw, 40_000);
    }
}
