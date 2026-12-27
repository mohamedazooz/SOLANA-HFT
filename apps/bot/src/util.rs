//! Small cross-module helpers: time, unit conversion, error
//! classification, and cycle-report logging.

use arb_errors::{ArbError, StateError};
use arb_executor::engine::CycleReport;
use arb_executor::ExecutionOutcome;
use arb_types::SnapshotRejection;
use serde_json::json;
use tracing::info;

use crate::audit::AuditLogger;

pub(crate) fn now_ms() -> u64 {
    arb_types::now_unix_ns().0 / 1_000_000
}

/// Converts a signed raw loan-mint PnL into lamports using the configured
/// `raw_per_lamport = num / den` valuation. Profits round down and losses
/// round away from zero; `None` means the valuation/result is unavailable.
pub(crate) fn raw_to_lamports(raw: i128, raw_per_lamport: Option<(u64, u64)>) -> Option<i64> {
    let (num, den) = raw_per_lamport?;
    if num == 0 || den == 0 {
        return None;
    }
    let lamports = arb_math::signed_mul_div_conservative(raw, den, num).ok()?;
    i64::try_from(lamports).ok()
}

pub(crate) fn is_fatal_state_error(err: &ArbError) -> bool {
    matches!(
        err,
        ArbError::State(StateError::Uncertain) | ArbError::State(StateError::ForkDetected { .. })
    )
}

pub(crate) fn is_incoherent_snapshot_error(err: &ArbError) -> bool {
    matches!(
        err,
        ArbError::Snapshot(SnapshotRejection::Incoherent { .. })
    )
}

/// Routine market/economics rejections (simulation gate, risk bounds,
/// empty pools, marginal-profit screens) are expected scanning outcomes,
/// not engine faults: they log at INFO and must not count toward
/// consecutive-failure kill-switch accounting.
pub(crate) fn is_routine_rejection(
    err: &ArbError,
    classified: &arb_errors::ClassifiedRejection,
) -> bool {
    matches!(err, ArbError::Risk(_) | ArbError::Simulation(_))
        || matches!(
            classified.code,
            "insufficient_bin_array_coverage"
                | "no_initialized_tick_in_range"
                | "below_minimum_trade_size"
                | "quote_snapshot_drift"
                | "marginal_spread"
                | "flash_fee_not_covered_by_marginal_prices"
        )
}

pub(crate) fn log_cycle_report(report: &CycleReport, audit: &AuditLogger) {
    let outcome_tag = match &report.outcome {
        ExecutionOutcome::Submitted { .. } => "submitted",
        ExecutionOutcome::BundleSubmitted { .. } => "bundle_submitted",
        ExecutionOutcome::SimulatedOnly { .. } => "simulated_only",
    };
    audit.emit(
        "cycle_outcome",
        json!({
            "outcome": outcome_tag,
            "signature": match &report.outcome {
                ExecutionOutcome::Submitted { signature, .. }
                | ExecutionOutcome::BundleSubmitted { signature, .. } => {
                    Some(signature.to_string())
                }
                ExecutionOutcome::SimulatedOnly { .. } => None,
            },
            "loan_amount": report.loan_amount,
            "gross_profit_raw": report.gross_profit_raw,
            "net_profit_raw": report.net_profit_raw,
            "cost_lamports": report.cost_lamports,
            "priority_fee_lamports": report.priority_fee_lamports,
            "tip_lamports": report.tip_lamports,
            "optimization_elapsed_ns": report.optimization_elapsed_ns,
            "candidates_evaluated": report.candidates_evaluated,
            "candidates_infeasible": report.candidates_infeasible,
            "pool_a": report.loop_def.pool_a.to_string(),
            "pool_b": report.loop_def.pool_b.to_string(),
        }),
    );
    match &report.outcome {
        ExecutionOutcome::Submitted {
            signature,
            units_consumed,
        } => {
            info!(
                signature = %signature,
                units = units_consumed,
                loan_amount = report.loan_amount,
                gross_profit_raw = report.gross_profit_raw,
                net_profit_raw = report.net_profit_raw,
                cost_lamports = report.cost_lamports,
                priority_fee_lamports = report.priority_fee_lamports,
                tip_lamports = report.tip_lamports,
                optimization_elapsed_ns = report.optimization_elapsed_ns,
                candidates_evaluated = report.candidates_evaluated,
                candidates_infeasible = report.candidates_infeasible,
                pool_a = %report.loop_def.pool_a,
                pool_b = %report.loop_def.pool_b,
                "transaction submitted"
            );
        }
        ExecutionOutcome::BundleSubmitted {
            bundle_id,
            signature,
            units_consumed,
        } => {
            info!(
                bundle_id = %bundle_id,
                signature = %signature,
                units = units_consumed,
                loan_amount = report.loan_amount,
                gross_profit_raw = report.gross_profit_raw,
                net_profit_raw = report.net_profit_raw,
                cost_lamports = report.cost_lamports,
                priority_fee_lamports = report.priority_fee_lamports,
                tip_lamports = report.tip_lamports,
                optimization_elapsed_ns = report.optimization_elapsed_ns,
                candidates_evaluated = report.candidates_evaluated,
                candidates_infeasible = report.candidates_infeasible,
                pool_a = %report.loop_def.pool_a,
                pool_b = %report.loop_def.pool_b,
                "bundle dispatched with locally extracted V1 signature; verify Jito correlation and finalized signature"
            );
        }
        ExecutionOutcome::SimulatedOnly {
            units_consumed,
            reason,
        } => {
            info!(
                units = units_consumed,
                reason = %reason,
                loan_amount = report.loan_amount,
                gross_profit_raw = report.gross_profit_raw,
                net_profit_raw = report.net_profit_raw,
                cost_lamports = report.cost_lamports,
                priority_fee_lamports = report.priority_fee_lamports,
                tip_lamports = report.tip_lamports,
                optimization_elapsed_ns = report.optimization_elapsed_ns,
                candidates_evaluated = report.candidates_evaluated,
                candidates_infeasible = report.candidates_infeasible,
                pool_a = %report.loop_def.pool_a,
                pool_b = %report.loop_def.pool_b,
                "profitable plan simulated (no submission)"
            );
        }
    }
}

#[cfg(test)]
mod profit_valuation_tests {
    use super::raw_to_lamports;

    #[test]
    fn missing_or_invalid_valuation_is_unavailable_not_zero() {
        assert_eq!(raw_to_lamports(0, None), None);
        assert_eq!(raw_to_lamports(1, None), None);
        assert_eq!(raw_to_lamports(1, Some((0, 1))), None);
        assert_eq!(raw_to_lamports(1, Some((1, 0))), None);
    }

    #[test]
    fn raw_profit_conversion_preserves_sign_and_fractional_units() {
        assert_eq!(raw_to_lamports(150, Some((150, 1))), Some(1));
        assert_eq!(raw_to_lamports(-300, Some((150, 1))), Some(-2));
        assert_eq!(raw_to_lamports(75, Some((150, 1))), Some(0));
        // A fractional loss must not be rounded toward zero.
        assert_eq!(raw_to_lamports(-75, Some((150, 1))), Some(-1));
    }
}
