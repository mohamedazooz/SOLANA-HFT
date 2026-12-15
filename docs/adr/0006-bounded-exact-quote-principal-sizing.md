# ADR 0006: Bounded exact-quote principal sizing

- Status: Accepted for two-leg and multi-hop production evaluation
- Date: 2026-12-16

## Context

The production loop previously called a continuous analytical optimizer that
returned one principal and then performed one exact protocol quote. DLMM bin
boundaries, dynamic fees and integer rounding can make route profit
non-unimodal, so a single continuous optimum is not enough to select the best
executable raw amount.

## Decision

The continuous/analytical model supplies candidate hints and boundaries. The
production two-leg path evaluates a bounded, depth-aware candidate set with
the ordinary protocol quote and fee ledger. A scored objective ranks exact
plans by net profit after fixed transaction costs and the candidate-specific
Jito profit share. Active unsupported token extensions are classified as
size-invariant failures and stop further principal probes for that mint.

Multi-hop route preselection uses a smaller fixed budget (12 exact candidate probes per route); full route execution uses the configured optimizer budget. The scanner uses the adaptive default budget. The adaptive search is finite and reports evaluated/infeasible counts. A candidate
set that is not fully evaluated must not be described as an exhaustive
maximum over its full raw-unit range.

Priority fees in measured-CU mode are calculated after simulation from the
actual selected transaction's CU limit and route-scoped recent fee samples.
The final plan is re-priced and re-admitted before execution. Alternate loan
sizes are not individually simulated for CU yet, so candidate-specific
compute-cost optimality is not claimed.

## Consequences

- Loan size is no longer fixed to the one-shot analytical amount.
- Dynamic Jito tip participates in candidate ranking and is re-applied to the
  selected plan through the same checked fee ledger.
- Protocol quotes, not continuous curves, decide the selected size across two-leg and multi-hop paths.
- Multi-hop route preselection and execution use the same tip-aware scored exact-quote converger as the scanner.
- Search cost is bounded and observable; unsupported mint extensions do not
  consume the full amount-search budget.
- Measured-CU and final net-profit admission remain mandatory execution gates.
