//! Per-cycle discovery funnel counters (relaxed atomics).

use std::sync::atomic::{AtomicU64, Ordering};

/// Aggregated funnel counts for one engine cycle (reset at cycle start).
#[derive(Debug, Default)]
pub struct DiscoveryFunnel {
    pub loops_ready: AtomicU64,
    pub state_valid: AtomicU64,
    pub marginal_pass: AtomicU64,
    pub marginal_reject: AtomicU64,
    pub exact_priced: AtomicU64,
    pub quote_failed: AtomicU64,
    pub profit_calculated: AtomicU64,
    pub above_min_profit: AtomicU64,
    pub risk_pass: AtomicU64,
    pub risk_reject: AtomicU64,
    pub execution_eligible: AtomicU64,
    pub execution_unavailable: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DiscoveryFunnelSnapshot {
    pub loops_ready: u64,
    pub state_valid: u64,
    pub marginal_pass: u64,
    pub marginal_reject: u64,
    pub exact_priced: u64,
    pub quote_failed: u64,
    pub profit_calculated: u64,
    pub above_min_profit: u64,
    pub risk_pass: u64,
    pub risk_reject: u64,
    pub execution_eligible: u64,
    pub execution_unavailable: u64,
}

impl DiscoveryFunnel {
    pub fn reset(&self) {
        for c in [
            &self.loops_ready,
            &self.state_valid,
            &self.marginal_pass,
            &self.marginal_reject,
            &self.exact_priced,
            &self.quote_failed,
            &self.profit_calculated,
            &self.above_min_profit,
            &self.risk_pass,
            &self.risk_reject,
            &self.execution_eligible,
            &self.execution_unavailable,
        ] {
            c.store(0, Ordering::Relaxed);
        }
    }

    pub fn snapshot(&self) -> DiscoveryFunnelSnapshot {
        DiscoveryFunnelSnapshot {
            loops_ready: self.loops_ready.load(Ordering::Relaxed),
            state_valid: self.state_valid.load(Ordering::Relaxed),
            marginal_pass: self.marginal_pass.load(Ordering::Relaxed),
            marginal_reject: self.marginal_reject.load(Ordering::Relaxed),
            exact_priced: self.exact_priced.load(Ordering::Relaxed),
            quote_failed: self.quote_failed.load(Ordering::Relaxed),
            profit_calculated: self.profit_calculated.load(Ordering::Relaxed),
            above_min_profit: self.above_min_profit.load(Ordering::Relaxed),
            risk_pass: self.risk_pass.load(Ordering::Relaxed),
            risk_reject: self.risk_reject.load(Ordering::Relaxed),
            execution_eligible: self.execution_eligible.load(Ordering::Relaxed),
            execution_unavailable: self.execution_unavailable.load(Ordering::Relaxed),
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
