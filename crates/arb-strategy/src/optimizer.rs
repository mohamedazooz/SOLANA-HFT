//! Bounded loan-size search (docs/04): `A* = argmax_A net_X(A)`.
//!
//! DLMM profit as a function of loan size is NOT assumed unimodal or smooth
//! (bin boundaries and dynamic fees create discontinuities). The search is a
//! bounded candidate evaluation: a geometric doubling ladder plus a linear
//! grid covers the domain globally, then a shrinking-step local refinement
//! probes the neighborhood of the best feasible candidate. Every evaluation
//! budget unit is spent on a full `evaluate_loop`; infeasible candidates are
//! counted and recorded, never silently dropped. The total number of
//! evaluations is capped by the caller's budget.

use crate::{evaluate_loop, ArbLoop, ArbPlan, ExternalCosts};
use arb_errors::{ArbError, ArbResult};
use arb_protocol_interface::{DexAdapter, FlashLoanSource};
use arb_types::SnapshotView;
use std::collections::HashMap;

/// Loan-size domain constraints for one optimization run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizingBounds {
    /// Smallest borrowable principal (must be >= 1).
    pub min_loan_amount: u64,
    /// Largest principal to probe (risk caps and reserve liquidity caps are
    /// the caller's responsibility to encode here).
    pub max_loan_amount: u64,
}

/// Result of a successful bounded sizing search.
#[derive(Debug, Clone)]
pub struct SizingReport {
    /// Best feasible plan found (highest conservative net profit).
    pub plan: ArbPlan,
    /// Candidates actually evaluated through `evaluate_loop`.
    pub evaluated: usize,
    /// Candidates whose evaluation returned an error (infeasible at that size).
    pub infeasible: usize,
    /// Candidates dropped because the evaluation budget was exhausted.
    pub skipped_by_budget: usize,
    /// Total distinct candidates generated.
    pub total_candidates: usize,
}

/// Search the loan-size domain and return the best feasible plan.
///
/// The evaluation is memoized per loan amount: the same view is reused for the
/// whole search, so a candidate's net profit is a pure function of its size.
pub fn optimize_loan_amount(
    loop_def: &ArbLoop,
    flash_source: &dyn FlashLoanSource,
    dex: &dyn DexAdapter,
    view: &SnapshotView,
    bounds: SizingBounds,
    max_candidates: usize,
    costs: &ExternalCosts,
) -> ArbResult<SizingReport> {
    if bounds.min_loan_amount == 0 {
        return Err(ArbError::Optimizer(
            "sizing bounds: min_loan_amount must be >= 1".into(),
        ));
    }
    if bounds.max_loan_amount < bounds.min_loan_amount {
        return Err(ArbError::Optimizer(format!(
            "sizing bounds: max {} < min {}",
            bounds.max_loan_amount, bounds.min_loan_amount
        )));
    }
    if max_candidates == 0 {
        return Err(ArbError::Optimizer(
            "sizing bounds: candidate budget must be >= 1".into(),
        ));
    }

    let candidates = generate_candidates(
        bounds.min_loan_amount,
        bounds.max_loan_amount,
        max_candidates,
    );
    let total_candidates = candidates.len();

    let mut memo: HashMap<u64, Option<i128>> = HashMap::new();
    let mut best_amount: Option<u64> = None;
    let mut best_net: i128 = i128::MIN;
    let mut infeasible = 0usize;
    let mut evaluated = 0usize;
    let mut budget = max_candidates;

    let probe = |amount: u64,
                     memo: &mut HashMap<u64, Option<i128>>,
                     best_amount: &mut Option<u64>,
                     best_net: &mut i128,
                     infeasible: &mut usize,
                     evaluated: &mut usize,
                     budget: &mut usize|
     -> ArbResult<()> {
        if *budget == 0 {
            return Ok(());
        }
        if memo.contains_key(&amount) {
            return Ok(());
        }
        *budget -= 1;
        match evaluate_loop(loop_def, flash_source, dex, view, amount, costs) {
            Ok(plan) => {
                *evaluated += 1;
                let net = plan.net_profit_raw;
                memo.insert(amount, Some(net));
                if net > *best_net {
                    *best_net = net;
                    *best_amount = Some(amount);
                }
            }
            Err(_) => {
                *infeasible += 1;
                memo.insert(amount, None);
            }
        }
        Ok(())
    };

    for &amount in &candidates {
        probe(
            amount,
            &mut memo,
            &mut best_amount,
            &mut best_net,
            &mut infeasible,
            &mut evaluated,
            &mut budget,
        )?;
    }

    if budget > 0 {
        if let Some(current) = best_amount {
            let mut step = ((bounds.max_loan_amount - bounds.min_loan_amount) / 4).max(1);
            let mut improved_locally = true;
            while budget > 0 && step >= 1 && improved_locally {
                improved_locally = false;
                let upsides = [
                    current.saturating_sub(step).max(bounds.min_loan_amount),
                    current.saturating_add(step).min(bounds.max_loan_amount),
                ];
                for candidate in upsides {
                    if budget == 0 {
                        break;
                    }
                    let before = best_net;
                    probe(
                        candidate,
                        &mut memo,
                        &mut best_amount,
                        &mut best_net,
                        &mut infeasible,
                        &mut evaluated,
                        &mut budget,
                    )?;
                    if best_net > before {
                        improved_locally = true;
                        break;
                    }
                }
                if !improved_locally {
                    step /= 2;
                }
            }
        }
    }

    let skipped_by_budget = total_candidates.saturating_sub(evaluated + infeasible);
    let chosen = best_amount.ok_or_else(|| {
        ArbError::Optimizer(format!(
            "no feasible loan amount in [{}, {}]: evaluated {evaluated}, infeasible {infeasible}",
            bounds.min_loan_amount, bounds.max_loan_amount
        ))
    })?;

    let plan = evaluate_loop(loop_def, flash_source, dex, view, chosen, costs)?;
    Ok(SizingReport {
        plan,
        evaluated,
        infeasible,
        skipped_by_budget,
        total_candidates,
    })
}

/// Global candidate set: endpoints, a geometric doubling ladder from `lo`,
/// then a linear grid filling the remaining budget. Sorted, deduplicated,
/// and never exceeding the evaluation budget (endpoints always kept).
fn generate_candidates(lo: u64, hi: u64, budget: usize) -> Vec<u64> {
    if lo == hi {
        return vec![lo];
    }

    let budget = budget.max(2);
    let span = u128::from(hi - lo);
    let lo_u = u128::from(lo);

    let mut set: Vec<u64> = vec![lo, hi];
    let mut ladder = lo;
    while ladder <= hi / 2 && set.len() < budget {
        ladder = ladder.saturating_mul(2);
        set.push(ladder.min(hi));
    }

    set.sort_unstable();
    set.dedup();

    if set.len() < budget {
        let remaining = budget - set.len();
        for i in 1..remaining {
            let offset = arb_math::mul_div_floor(span, u128::from(i as u64), u128::from(remaining as u64))
                .unwrap_or(span)
                .min(span);
            set.push(u64::try_from(lo_u + offset).unwrap_or(hi));
        }
        set.sort_unstable();
        set.dedup();
    }

    if set.len() <= budget {
        return set;
    }

    let stride = set.len().div_ceil(budget);
    let mut thinned: Vec<u64> = Vec::with_capacity(budget);
    for (idx, amount) in set.iter().enumerate() {
        if idx % stride == 0 || idx + 1 == set.len() {
            thinned.push(*amount);
        }
    }
    thinned.sort_unstable();
    thinned.dedup();
    thinned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_cover_endpoints_and_dedup() {
        let c = generate_candidates(1_000, 1_000, 16);
        assert_eq!(c, vec![1_000]);

        let c = generate_candidates(1_000, 64_000, 32);
        assert_eq!(c.first(), Some(&1_000));
        assert_eq!(c.last(), Some(&64_000));
        assert!(c.windows(2).all(|w| w[0] < w[1]));
        assert!(c.contains(&2_000));
        assert!(c.contains(&32_000));
    }

    #[test]
    fn candidates_thin_to_budget_keeping_endpoints() {
        let c = generate_candidates(1, 1_000_000, 8);
        assert!(c.len() <= 8, "len {}", c.len());
        assert_eq!(c.first(), Some(&1));
        assert_eq!(c.last(), Some(&1_000_000));
        assert!(c.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn candidates_single_point_domain() {
        assert_eq!(generate_candidates(7, 7, 1), vec![7]);
    }
}
