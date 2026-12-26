//! Per-cycle discovery funnel counters (relaxed atomics).

use std::sync::atomic::{AtomicU64, Ordering};

/// Aggregated funnel counts for one engine cycle (reset at cycle start).
#[derive(Debug, Default)]
pub struct DiscoveryFunnel {
    pub loops_ready: AtomicU64,
    pub state_valid: AtomicU64,
    pub marginal_pass: AtomicU64,
    pub marginal_reject: AtomicU64,
    /// Loops for which the bounded optimizer returned at least one valid plan.
    pub exact_priced: AtomicU64,
    /// Candidate loan sizes that produced a valid exact plan.
    pub candidate_quotes_evaluated: AtomicU64,
    /// Candidate loan sizes whose quote/evaluation returned an error.
    pub candidate_quotes_failed: AtomicU64,
    /// Loop-level sizing searches that produced no feasible plan.
    pub sizing_infeasible: AtomicU64,
    pub quote_failed: AtomicU64,
    pub profit_calculated: AtomicU64,
    pub above_min_profit: AtomicU64,
    pub risk_pass: AtomicU64,
    pub risk_reject: AtomicU64,
    pub execution_eligible: AtomicU64,
    pub execution_unavailable: AtomicU64,
    pub multi_hop_routes_seen: AtomicU64,
    pub multi_hop_invalid_route: AtomicU64,
    pub multi_hop_view_reject: AtomicU64,
    pub multi_hop_oracle_reject: AtomicU64,
    pub multi_hop_priority_fee_reject: AtomicU64,
    pub multi_hop_priority_fee_preselection_bound_lamports: AtomicU64,
    pub multi_hop_post_measured_profit_reject: AtomicU64,
    pub multi_hop_sizing_reject: AtomicU64,
    pub multi_hop_profit_reject: AtomicU64,
    pub multi_hop_selected: AtomicU64,
    pub multi_hop_selection_elapsed_us: AtomicU64,
    pub multi_hop_sizing_candidates_evaluated: AtomicU64,
    pub multi_hop_sizing_candidates_infeasible: AtomicU64,
    pub multi_hop_tip_convergence_passes: AtomicU64,
    /// Bundles rejected because the tip budget could not clear the required
    /// market/protocol floor (never dispatched).
    pub jito_tip_reject: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DiscoveryFunnelSnapshot {
    pub loops_ready: u64,
    pub state_valid: u64,
    pub marginal_pass: u64,
    pub marginal_reject: u64,
    pub exact_priced: u64,
    pub candidate_quotes_evaluated: u64,
    pub candidate_quotes_failed: u64,
    pub sizing_infeasible: u64,
    pub quote_failed: u64,
    pub profit_calculated: u64,
    pub above_min_profit: u64,
    pub risk_pass: u64,
    pub risk_reject: u64,
    pub execution_eligible: u64,
    pub execution_unavailable: u64,
    pub multi_hop_routes_seen: u64,
    pub multi_hop_invalid_route: u64,
    pub multi_hop_view_reject: u64,
    pub multi_hop_oracle_reject: u64,
    pub multi_hop_priority_fee_reject: u64,
    pub multi_hop_priority_fee_preselection_bound_lamports: u64,
    pub multi_hop_post_measured_profit_reject: u64,
    pub multi_hop_sizing_reject: u64,
    pub multi_hop_profit_reject: u64,
    pub multi_hop_selected: u64,
    pub multi_hop_selection_elapsed_us: u64,
    pub multi_hop_sizing_candidates_evaluated: u64,
    pub multi_hop_sizing_candidates_infeasible: u64,
    pub multi_hop_tip_convergence_passes: u64,
    pub jito_tip_reject: u64,
}

impl DiscoveryFunnel {
    pub fn reset(&self) {
        for c in [
            &self.loops_ready,
            &self.state_valid,
            &self.marginal_pass,
            &self.marginal_reject,
            &self.exact_priced,
            &self.candidate_quotes_evaluated,
            &self.candidate_quotes_failed,
            &self.sizing_infeasible,
            &self.quote_failed,
            &self.profit_calculated,
            &self.above_min_profit,
            &self.risk_pass,
            &self.risk_reject,
            &self.execution_eligible,
            &self.execution_unavailable,
            &self.multi_hop_routes_seen,
            &self.multi_hop_invalid_route,
            &self.multi_hop_view_reject,
            &self.multi_hop_oracle_reject,
            &self.multi_hop_priority_fee_reject,
            &self.multi_hop_priority_fee_preselection_bound_lamports,
            &self.multi_hop_post_measured_profit_reject,
            &self.multi_hop_sizing_reject,
            &self.multi_hop_profit_reject,
            &self.multi_hop_selected,
            &self.multi_hop_selection_elapsed_us,
            &self.multi_hop_sizing_candidates_evaluated,
            &self.multi_hop_sizing_candidates_infeasible,
            &self.multi_hop_tip_convergence_passes,
            &self.jito_tip_reject,
        ] {
            c.store(0, Ordering::Relaxed);
        }
    }

    /// Saturating decrement used when a later, more authoritative
    /// repricing (measured-CU priority fee in `run_once`) revokes a
    /// verdict previously counted by `evaluate_loop_opportunity`.
    /// Without this, `above_min_profit`/`execution_eligible` stay
    /// positive for a route whose final net profit is below the
    /// threshold, contradicting the cycle's `best_net_profit_raw`
    /// (RUN14 funnel inconsistency).
    fn decrement(counter: &AtomicU64) {
        let mut current = counter.load(Ordering::Relaxed);
        while current > 0 {
            match counter.compare_exchange_weak(
                current,
                current.saturating_sub(1),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    /// Revoke the three counters incremented when a plan was first
    /// judged profitable + risk-passed + execution-eligible, after a
    /// measured-CU reprice drops its net profit below the minimum.
    pub fn revoke_execution_eligible(&self) {
        Self::decrement(&self.above_min_profit);
        Self::decrement(&self.risk_pass);
        Self::decrement(&self.execution_eligible);
    }

    pub fn snapshot(&self) -> DiscoveryFunnelSnapshot {
        DiscoveryFunnelSnapshot {
            loops_ready: self.loops_ready.load(Ordering::Relaxed),
            state_valid: self.state_valid.load(Ordering::Relaxed),
            marginal_pass: self.marginal_pass.load(Ordering::Relaxed),
            marginal_reject: self.marginal_reject.load(Ordering::Relaxed),
            exact_priced: self.exact_priced.load(Ordering::Relaxed),
            candidate_quotes_evaluated: self.candidate_quotes_evaluated.load(Ordering::Relaxed),
            candidate_quotes_failed: self.candidate_quotes_failed.load(Ordering::Relaxed),
            sizing_infeasible: self.sizing_infeasible.load(Ordering::Relaxed),
            quote_failed: self.quote_failed.load(Ordering::Relaxed),
            profit_calculated: self.profit_calculated.load(Ordering::Relaxed),
            above_min_profit: self.above_min_profit.load(Ordering::Relaxed),
            risk_pass: self.risk_pass.load(Ordering::Relaxed),
            risk_reject: self.risk_reject.load(Ordering::Relaxed),
            execution_eligible: self.execution_eligible.load(Ordering::Relaxed),
            execution_unavailable: self.execution_unavailable.load(Ordering::Relaxed),
            multi_hop_routes_seen: self.multi_hop_routes_seen.load(Ordering::Relaxed),
            multi_hop_invalid_route: self.multi_hop_invalid_route.load(Ordering::Relaxed),
            multi_hop_view_reject: self.multi_hop_view_reject.load(Ordering::Relaxed),
            multi_hop_oracle_reject: self.multi_hop_oracle_reject.load(Ordering::Relaxed),
            multi_hop_priority_fee_reject: self
                .multi_hop_priority_fee_reject
                .load(Ordering::Relaxed),
            multi_hop_priority_fee_preselection_bound_lamports: self
                .multi_hop_priority_fee_preselection_bound_lamports
                .load(Ordering::Relaxed),
            multi_hop_post_measured_profit_reject: self
                .multi_hop_post_measured_profit_reject
                .load(Ordering::Relaxed),
            multi_hop_sizing_reject: self.multi_hop_sizing_reject.load(Ordering::Relaxed),
            multi_hop_profit_reject: self.multi_hop_profit_reject.load(Ordering::Relaxed),
            multi_hop_selected: self.multi_hop_selected.load(Ordering::Relaxed),
            multi_hop_selection_elapsed_us: self
                .multi_hop_selection_elapsed_us
                .load(Ordering::Relaxed),
            multi_hop_sizing_candidates_evaluated: self
                .multi_hop_sizing_candidates_evaluated
                .load(Ordering::Relaxed),
            multi_hop_sizing_candidates_infeasible: self
                .multi_hop_sizing_candidates_infeasible
                .load(Ordering::Relaxed),
            multi_hop_tip_convergence_passes: self
                .multi_hop_tip_convergence_passes
                .load(Ordering::Relaxed),
            jito_tip_reject: self.jito_tip_reject.load(Ordering::Relaxed),
        }
    }

    /// Legacy triple for backward-compatible logs.
    pub fn legacy_triple(&self) -> (u64, u64, u64) {
        (
            self.marginal_pass.load(Ordering::Relaxed),
            self.exact_priced.load(Ordering::Relaxed),
            self.above_min_profit.load(Ordering::Relaxed),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{DiscoveryFunnel, Ordering};

    #[test]
    fn revoke_execution_eligible_decrements_and_saturates() {
        let funnel = DiscoveryFunnel::default();
        // Revoking an empty funnel must saturate at zero, never wrap.
        funnel.revoke_execution_eligible();
        let snap = funnel.snapshot();
        assert_eq!(snap.above_min_profit, 0);
        assert_eq!(snap.risk_pass, 0);
        assert_eq!(snap.execution_eligible, 0);

        funnel.above_min_profit.store(2, Ordering::Relaxed);
        funnel.risk_pass.store(2, Ordering::Relaxed);
        funnel.execution_eligible.store(2, Ordering::Relaxed);
        funnel.revoke_execution_eligible();
        let snap = funnel.snapshot();
        assert_eq!(snap.above_min_profit, 1);
        assert_eq!(snap.risk_pass, 1);
        assert_eq!(snap.execution_eligible, 1);
        // Invariant: eligible can never exceed risk-passed can never
        // exceed above-min-profit on the same cohort.
        assert!(snap.execution_eligible <= snap.risk_pass);
        assert!(snap.risk_pass <= snap.above_min_profit);
    }
}
