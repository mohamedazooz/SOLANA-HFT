//! Bound on live signatures for one process.
//!
//! A single engine cycle can evaluate every ready loop and then a multi-hop
//! route. `--max-live-submits` counts only `Submitted` and `BundleSubmitted`.
//! `SimulatedOnly` does not consume the budget, so the search continues.
//! `None` preserves the historical unbounded behavior.

use std::time::Duration;

use arb_executor::ExecutionOutcome;

/// After the budget is spent, poll landing status at most this long before
/// exiting. A stuck status must not keep the signer process alive.
pub(crate) const LIVE_SUBMIT_CONFIRM_WAIT: Duration = Duration::from_secs(120);

/// How many live submissions this process may sign.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LiveSubmitBudget {
    max: Option<u64>,
    used: u64,
}

impl LiveSubmitBudget {
    pub(crate) fn unlimited() -> Self {
        Self { max: None, used: 0 }
    }

    pub(crate) fn limited(max: u64) -> Self {
        Self {
            max: Some(max),
            used: 0,
        }
    }

    pub(crate) fn is_bounded(&self) -> bool {
        self.max.is_some()
    }

    pub(crate) fn used(&self) -> u64 {
        self.used
    }

    /// False once `used` has reached a finite maximum, including a maximum of zero.
    pub(crate) fn allows_execution(&self) -> bool {
        match self.max {
            None => true,
            Some(max) => self.used < max,
        }
    }

    pub(crate) fn is_exhausted(&self) -> bool {
        !self.allows_execution()
    }

    /// Counts a live signature. Returns true when that signature exhausts the budget.
    /// Unlimited budgets never count and never exhaust.
    pub(crate) fn observe(&mut self, outcome: &ExecutionOutcome) -> bool {
        if self.max.is_none() || !is_live_submit(outcome) {
            return false;
        }
        self.used = self.used.saturating_add(1);
        self.is_exhausted()
    }
}

pub(crate) fn is_live_submit(outcome: &ExecutionOutcome) -> bool {
    match outcome {
        ExecutionOutcome::Submitted { .. } | ExecutionOutcome::BundleSubmitted { .. } => true,
        ExecutionOutcome::SimulatedOnly { .. } => false,
    }
}

pub(crate) fn live_submit_signature(outcome: &ExecutionOutcome) -> Option<&str> {
    match outcome {
        ExecutionOutcome::Submitted { signature, .. }
        | ExecutionOutcome::BundleSubmitted { signature, .. } => Some(signature.as_str()),
        ExecutionOutcome::SimulatedOnly { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{live_submit_signature, LiveSubmitBudget};
    use arb_executor::ExecutionOutcome;

    fn submitted(name: &str) -> ExecutionOutcome {
        ExecutionOutcome::Submitted {
            signature: format!("{name}-sig"),
            units_consumed: 10,
        }
    }

    #[test]
    fn second_loop_is_not_executed_after_one_live_submit() {
        let mut budget = LiveSubmitBudget::limited(1);
        let mut executed = Vec::new();
        for name in ["loop-a", "loop-b"] {
            if !budget.allows_execution() {
                break;
            }
            executed.push(name);
            let outcome = submitted(name);
            let exhausted = budget.observe(&outcome);
            assert_eq!(
                live_submit_signature(&outcome),
                Some(format!("{name}-sig")).as_deref()
            );
            if exhausted {
                break;
            }
        }
        assert_eq!(executed, ["loop-a"]);
        assert!(budget.is_exhausted());
        assert!(!budget.allows_execution());
    }

    #[test]
    fn bundle_submit_consumes_the_same_budget() {
        let mut budget = LiveSubmitBudget::limited(1);
        let outcome = ExecutionOutcome::BundleSubmitted {
            bundle_id: "bundle".to_string(),
            signature: "bundle-sig".to_string(),
            units_consumed: 12,
        };
        assert!(budget.observe(&outcome));
        assert!(!budget.allows_execution());
    }

    #[test]
    fn simulation_only_does_not_consume_the_one_submit_budget() {
        let mut budget = LiveSubmitBudget::limited(1);
        let outcome = ExecutionOutcome::SimulatedOnly {
            units_consumed: 5,
            reason: "shadow".to_string(),
        };
        assert!(!budget.observe(&outcome));
        assert!(budget.allows_execution());
        assert!(live_submit_signature(&outcome).is_none());
    }

    #[test]
    fn unlimited_budget_executes_every_loop() {
        let mut budget = LiveSubmitBudget::unlimited();
        let mut executed = 0usize;
        for _ in 0..2 {
            if !budget.allows_execution() {
                break;
            }
            executed += 1;
            let outcome = submitted("loop");
            if budget.observe(&outcome) {
                break;
            }
        }
        assert_eq!(executed, 2);
        assert!(!budget.is_bounded());
        assert!(!budget.is_exhausted());
    }
}
