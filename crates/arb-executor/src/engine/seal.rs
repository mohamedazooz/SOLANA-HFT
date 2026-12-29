use super::Engine;
use crate::tx_budget::ValidatedTxBudget;
use crate::tx_budget::HEADROOM_BPS_UNITY;
use arb_config::ComputeUnitLimitMode;
use arb_config::RiskConfig;
use arb_errors::ArbError;
use arb_errors::ArbResult;
use arb_errors::SimulationError;
use arb_tx::seal_message_v1;
use arb_tx::ComposedFlashArb;
use arb_tx::SealedV1;
use arb_tx::TxConstraints;
use arb_tx::V1Budget;
use arb_tx::MAX_COMPUTE_UNIT_LIMIT;

impl Engine {
    /// Seal the composed transaction and, in `Measured` CU mode, probe the
    /// simulator at the ceiling and re-seal at the tuned limit (A4).
    pub(super) fn seal_for_execution(
        &self,
        user: &solana_pubkey::Pubkey,
        composed: &ComposedFlashArb,
        budget: &mut V1Budget,
        blockhash_hash: solana_sdk::hash::Hash,
        constraints: &TxConstraints,
        effective_staleness: u64,
    ) -> ArbResult<(SealedV1, RiskConfig, Option<crate::SimulationReport>)> {
        // Fail-closed budget validation (stricter than the `arb-tx` seal
        // checks): loaded-accounts limit in (32 KiB, 64 MiB], valid heap,
        // and no ComputeBudgetProgram instructions in a V1 transaction —
        // V1 budget limits live in the message transactionConfig.
        let budget_error = |e: crate::tx_budget::TxBudgetError| {
            ArbError::Executor(format!("invalid tx budget: {e}"))
        };
        ValidatedTxBudget::validate_loaded_accounts_data_size_limit(
            budget.loaded_accounts_data_size_limit,
        )
        .map_err(budget_error)?;
        ValidatedTxBudget::validate_heap_size(budget.heap_size).map_err(budget_error)?;
        ValidatedTxBudget::validate_v1_instructions(&composed.instructions)
            .map_err(budget_error)?;
        let mut execution_risk = self.risk.clone();
        execution_risk.max_staleness_slots = effective_staleness;
        let mut sealed = seal_message_v1(
            user,
            &composed.instructions,
            budget,
            blockhash_hash,
            constraints,
        )?;
        let mut measured_probe: Option<crate::SimulationReport> = None;
        if self.risk.compute_unit_limit_mode == ComputeUnitLimitMode::Measured {
            let probe_report = self
                .executor
                .simulator
                .simulate(&sealed)
                .map_err(|e| ArbError::Simulation(SimulationError::Failed(e.to_string())))?;
            if probe_report.units_consumed > u64::from(MAX_COMPUTE_UNIT_LIMIT) {
                return Err(ArbError::Simulation(SimulationError::ComputeUnits {
                    units: probe_report.units_consumed,
                    max: u64::from(MAX_COMPUTE_UNIT_LIMIT),
                }));
            }
            // Validated derivation: total headroom = 10_000 bps (1.00x) +
            // configured safety margin; zero simulated units and sub-unity
            // headroom are rejected instead of clamping to a 1-CU budget.
            let headroom_bps = HEADROOM_BPS_UNITY
                .checked_add(self.risk.cu_safety_margin_bps)
                .ok_or_else(|| {
                    ArbError::Executor("cu_safety_margin_bps headroom overflow".to_string())
                })?;
            let clamped = ValidatedTxBudget::derive_cu_limit(
                probe_report.units_consumed,
                headroom_bps,
                self.risk.cu_fixed_overhead,
            )
            .map_err(|e| ArbError::Executor(format!("invalid measured CU budget: {e}")))?;
            if clamped != budget.compute_unit_limit {
                budget.compute_unit_limit = clamped;
                execution_risk.compute_unit_limit = clamped;
                sealed = seal_message_v1(
                    user,
                    &composed.instructions,
                    budget,
                    blockhash_hash,
                    constraints,
                )?;
                measured_probe =
                    Some(self.executor.simulator.simulate(&sealed).map_err(|e| {
                        ArbError::Simulation(SimulationError::Failed(e.to_string()))
                    })?);
            } else {
                measured_probe = Some(probe_report);
            }
        }
        Ok((sealed, execution_risk, measured_probe))
    }
}
