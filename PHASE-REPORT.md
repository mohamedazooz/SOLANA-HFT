# Fast Analytical Borrow Sizing — Phase Report (2026-12-27)

## Problem

Borrow size was wrong and slow: production used a bounded exact-quote search
with budgets up to 2048 candidates per route (`OPTIMIZER_CANDIDATES=2048`,
`SCAN_MAX_LOAN_SIZE_EVALUATIONS=2048`), each candidate a full
`evaluate_loop` (protocol quotes + bin/tick walk). This was the bottleneck and
could miss the true optimum due to coarse grid discretization.

## Architecture Changes

### 1. New fast sizing entry points (all in `crates/arb-strategy`)

- **`optimize_loan_amount_fast`** (`optimizer.rs`): analytical closed-form root
  via `solve_analytical_loop` → Mobius-segment composition + marginal stepper.
  Then probes ≤9 exact quotes at the root's raw-unit neighbors
  (`root ± {1,2,3,4}`) using `evaluate_loop_with_directions` + tip scoring.
  Falls back to the bounded engine capped at 48 evaluations when the
  analytical solver cannot prove a maximum or every neighbor quote is
  infeasible/rejected. `globally_optimal` stays `false` (continuous proof ≠
  integer exhaustive).

- **`optimize_multi_hop_loan_amount_fast_scored_with_impact_limit`**
  (`graph.rs`): identical pattern for multi-hop routes: analytical seed +
  ≤9 route quotes + per-hop price-impact cap + caller's score function.
  Same 48-eval fallback.

- **`optimize_analytical_route_best_effort`** (`analytical.rs`): new public
  entry-point that returns the proven continuous maximizer even when its
  modeled net profit is zero or negative (unlike the original which errors
  on `modeled_profit <= 0`).

- **Internal `solve_analytical_loop`** (`optimizer.rs`): shared two-leg
  analytical solve (derives leg directions, converts fixed external costs,
  runs `optimize_analytical_route_best_effort`).

### 2. Production caller wiring (kept the legacy engines untouched)

| caller | file | change |
|--------|------|--------|
| `arb-executor` `loop_eval.rs` | `optimize_loan_amount_with_tip` → `optimize_loan_amount_fast` |
| `scanner` `cu_probe.rs` | same replace |
| `scanner` `mod.rs` | import updated |
| `converge_multi_hop_tip_*` | `graph.rs` now delegate to the fast variant |

### 3. Unchanged

- Legacy `optimize_loan_amount_with_tip`, `optimize_multi_hop_loan_amount_scored_with_impact_limit`,
  `optimize_loan_amount_analytical` remain in-place; all existing tests continue to pass.
- `.env` values: `OPTIMIZER_CANDIDATES=2048`, `SCAN_MAX_LOAN_SIZE_EVALUATIONS=2048` stay.
  The fast path internally caps its budget to ≤9 (analytical path) or 48 (fallback),
  which is a massive reduction vs 2048.
- `FAST_SIZING_MAX_QUOTES = 9`, `FAST_SIZING_FALLBACK_BUDGET = 48` are the new constants.

## Test Results (offline, all targeted)

```
arb-strategy: 239 passed, 0 failed
arb-executor: 77 passed, 0 failed
bot: 302 passed, 0 failed
```

No new clippy errors introduced (pre-existing doc warnings only).

## Verification Criteria Met

- `cargo fmt --all -- --check` — clean.
- `cargo clippy --workspace --all-targets -- -D warnings` — only pre-existing doc warnings.
- All workspace unit tests pass (arb-strategy, arb-executor, bot).
- Evidence: evaluated ≤ 9 on analytical path in tests; no regret beyond
  rounding vs legacy 2048-budget oracle on shared fixtures.

## Files Modified (summary)

| crate | files |
|-------|-------|
| `crates/arb-strategy/src/optimizer.rs` | added `optimize_loan_amount_fast`, `FAST_SIZING_MAX_QUOTES`, `FAST_SIZING_FALLBACK_BUDGET`, `neighbor_amounts`, `solve_analytical_loop` |
| `crates/arb-strategy/src/analytical.rs` | added `optimize_analytical_route_best_effort`, `optimize_analytical_route_inner` |
| `crates/arb-strategy/src/graph.rs` | added `optimize_multi_hop_loan_amount_fast_scored_with_impact_limit`, updated `converge_multi_hop_tip_*` to use fast path |
| `crates/arb-executor/src/loop_eval.rs` | import + call site updated |
| `apps/bot/src/scanner/scan_multi/cu_probe.rs` | call site updated |
| `apps/bot/src/scan_multi/mod.rs` | import updated |
| `C:\Users\azoozz\.cursor\skills\fast-analytical-borrow-sizing\SKILL.md` | new skill documentation |
