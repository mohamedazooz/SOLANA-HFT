//! Discovery funnel stages and inspectable profit breakdown (integer-only).

use serde::{Deserialize, Serialize};
use solana_pubkey::Pubkey;

/// Terminal stage reached for one loop evaluation in a cycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OpportunityStage {
    Discovered,
    StateValid,
    MarginalRejected,
    QuoteValid,
    ProfitCalculated,
    Profitable,
    RiskApproved,
    ExecutionEligible,
    SimulationValidated,
    SubmissionAuthorized,
}

/// Complete profit accounting row for logs, audit JSONL, and regression tests.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfitBreakdown {
    pub input_mint: Pubkey,
    pub input_amount: u64,
    pub swap1_output: u64,
    pub swap1_fee: u64,
    pub swap2_output: u64,
    pub swap2_fee: u64,
    pub flash_principal: u64,
    pub flash_fee: u64,
    pub network_fee_lamports: u64,
    pub priority_fee_lamports: u64,
    pub tip_lamports: u64,
    pub gross_profit_raw: i128,
    pub total_external_cost_loan_raw: i128,
    pub net_profit_raw: i128,
    pub min_required_profit_raw: i128,
    pub quote_slot: u64,
    pub decision: String,
    pub rejection_reason: Option<String>,
}

impl ProfitBreakdown {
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
