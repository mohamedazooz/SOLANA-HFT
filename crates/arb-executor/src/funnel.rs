//! Per-cycle discovery funnel counters (relaxed atomics).

use std::sync::atomic::{AtomicU64, Ordering};

/// Aggregated funnel counts for one engine cycle (reset at cycle start).
#[derive(Debug, Default)]
pub struct DiscoveryFunnel {
    /// Loops ready for evaluation in this cycle.
    pub loops_ready: AtomicU64,
    /// Loops whose required state validated.
    pub state_valid: AtomicU64,
    /// Loops passing the marginal-spread filter.
    pub marginal_pass: AtomicU64,
    /// Loops rejected by the marginal-spread filter.
    pub marginal_reject: AtomicU64,
    /// Loops for which the bounded optimizer returned at least one valid plan.
    pub exact_priced: AtomicU64,
    /// Candidate loan sizes that produced a valid exact plan.
    pub candidate_quotes_evaluated: AtomicU64,
    /// Candidate loan sizes whose quote/evaluation returned an error.
    pub candidate_quotes_failed: AtomicU64,
    /// Loop-level sizing searches that produced no feasible plan.
    pub sizing_infeasible: AtomicU64,
    /// Loops whose quoting failed.
    pub quote_failed: AtomicU64,
    /// Loops for which a profit was calculated.
    pub profit_calculated: AtomicU64,
    /// Loops whose calculated net profit cleared the minimum-profit threshold.
    pub above_min_profit: AtomicU64,
    /// Loops passing the risk gate.
    pub risk_pass: AtomicU64,
    /// Loops rejected by the risk gate.
    pub risk_reject: AtomicU64,
    /// Loops eligible for execution after passing the preceding stages.
    pub execution_eligible: AtomicU64,
    /// Profitable, risk-passing loops that could not be executed in this cycle.
    pub execution_unavailable: AtomicU64,
    /// Multi-hop routes seen during selection.
    pub multi_hop_routes_seen: AtomicU64,
    /// Multi-hop routes rejected as structurally invalid.
    pub multi_hop_invalid_route: AtomicU64,
    /// Multi-hop routes rejected when building their account view.
    pub multi_hop_view_reject: AtomicU64,
    /// Multi-hop routes rejected by their oracle quote.
    pub multi_hop_oracle_reject: AtomicU64,
    /// Multi-hop routes rejected by the priority-fee preselection bound.
    pub multi_hop_priority_fee_reject: AtomicU64,
    /// Preselection priority-fee bound in lamports used for multi-hop route selection.
    pub multi_hop_priority_fee_preselection_bound_lamports: AtomicU64,
    /// Multi-hop routes rejected by post-measured-CU profit repricing.
    pub multi_hop_post_measured_profit_reject: AtomicU64,
    /// Multi-hop routes rejected by the fast marginal spread filter (after
    /// borrow, pool, and Token-2022 fees) before exact sizing.
    pub multi_hop_marginal_reject: AtomicU64,
    /// Multi-hop routes rejected during borrow-size selection.
    pub multi_hop_sizing_reject: AtomicU64,
    /// Multi-hop routes rejected because their profit did not clear the required threshold.
    pub multi_hop_profit_reject: AtomicU64,
    /// Multi-hop routes selected for execution.
    pub multi_hop_selected: AtomicU64,
    /// Elapsed microseconds spent selecting a multi-hop route in this cycle.
    pub multi_hop_selection_elapsed_us: AtomicU64,
    /// Borrow-size candidates evaluated across multi-hop routes.
    pub multi_hop_sizing_candidates_evaluated: AtomicU64,
    /// Borrow-size candidates found infeasible across multi-hop routes.
    pub multi_hop_sizing_candidates_infeasible: AtomicU64,
    /// Dynamic-tip convergence passes run across multi-hop routes.
    pub multi_hop_tip_convergence_passes: AtomicU64,
    /// Bundles rejected because the tip budget could not clear the required
    /// market/protocol floor (never dispatched).
    pub jito_tip_reject: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default)]
/// Plain-value snapshot of one cycle's [`DiscoveryFunnel`] counters.
pub struct DiscoveryFunnelSnapshot {
    /// Snapshot of `loops_ready`.
    pub loops_ready: u64,
    /// Snapshot of `state_valid`.
    pub state_valid: u64,
    /// Snapshot of `marginal_pass`.
    pub marginal_pass: u64,
    /// Snapshot of `marginal_reject`.
    pub marginal_reject: u64,
    /// Snapshot of `exact_priced`.
    pub exact_priced: u64,
    /// Snapshot of `candidate_quotes_evaluated`.
    pub candidate_quotes_evaluated: u64,
    /// Snapshot of `candidate_quotes_failed`.
    pub candidate_quotes_failed: u64,
    /// Snapshot of `sizing_infeasible`.
    pub sizing_infeasible: u64,
    /// Snapshot of `quote_failed`.
    pub quote_failed: u64,
    /// Snapshot of `profit_calculated`.
    pub profit_calculated: u64,
    /// Snapshot of `above_min_profit`.
    pub above_min_profit: u64,
    /// Snapshot of `risk_pass`.
    pub risk_pass: u64,
    /// Snapshot of `risk_reject`.
    pub risk_reject: u64,
    /// Snapshot of `execution_eligible`.
    pub execution_eligible: u64,
    /// Snapshot of `execution_unavailable`.
    pub execution_unavailable: u64,
    /// Snapshot of `multi_hop_routes_seen`.
    pub multi_hop_routes_seen: u64,
    /// Snapshot of `multi_hop_invalid_route`.
    pub multi_hop_invalid_route: u64,
    /// Snapshot of `multi_hop_view_reject`.
    pub multi_hop_view_reject: u64,
    /// Snapshot of `multi_hop_oracle_reject`.
    pub multi_hop_oracle_reject: u64,
    /// Snapshot of `multi_hop_priority_fee_reject`.
    pub multi_hop_priority_fee_reject: u64,
    /// Snapshot of `multi_hop_priority_fee_preselection_bound_lamports`.
    pub multi_hop_priority_fee_preselection_bound_lamports: u64,
    /// Snapshot of `multi_hop_post_measured_profit_reject`.
    pub multi_hop_post_measured_profit_reject: u64,
    /// Snapshot of `multi_hop_marginal_reject`.
    pub multi_hop_marginal_reject: u64,
    /// Snapshot of `multi_hop_sizing_reject`.
    pub multi_hop_sizing_reject: u64,
    /// Snapshot of `multi_hop_profit_reject`.
    pub multi_hop_profit_reject: u64,
    /// Snapshot of `multi_hop_selected`.
    pub multi_hop_selected: u64,
    /// Snapshot of `multi_hop_selection_elapsed_us`.
    pub multi_hop_selection_elapsed_us: u64,
    /// Snapshot of `multi_hop_sizing_candidates_evaluated`.
    pub multi_hop_sizing_candidates_evaluated: u64,
    /// Snapshot of `multi_hop_sizing_candidates_infeasible`.
    pub multi_hop_sizing_candidates_infeasible: u64,
    /// Snapshot of `multi_hop_tip_convergence_passes`.
    pub multi_hop_tip_convergence_passes: u64,
    /// Snapshot of `jito_tip_reject`.
    pub jito_tip_reject: u64,
}

impl DiscoveryFunnel {
    /// Resets every funnel counter to zero for a new cycle.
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
            &self.multi_hop_marginal_reject,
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

    /// Returns a plain-value snapshot of all funnel counters.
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
            multi_hop_marginal_reject: self.multi_hop_marginal_reject.load(Ordering::Relaxed),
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
