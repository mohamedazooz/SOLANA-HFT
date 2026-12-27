# Flash-loan sizing and negative-profit audit — 2026-12-27

## Executive finding

The observed small principal and negative net results are two different failure modes:

1. **Search coverage:** the previous global candidate generator started at the minimum principal and spent most of its quote budget on a low-end geometric ×1.1 ladder. When the upper bound was the full Kamino reserve liquidity, this could consume the budget before economically relevant middle sizes were sampled. A sparse linear fill did not reliably repair the coverage gap.
2. **Route economics:** exact Mainnet measurements already show routes whose final token output is below the flash-loan repayment before external transaction costs. No larger borrow amount can make such a route profitable by itself. The optimizer must maximize exact net profit, not maximize principal or force a larger loan.

The current PR #138 addresses the first issue and a separate final-tip accounting defect. It does not claim that a profitable market opportunity exists.

## Evidence from this repository

### Borrow upper bound

The scanner computes the effective upper bound as:

`max_loan_amount = min(reserve_available, configured_max_notional_raw)`

The configured notional helper returns `UNLIMITED_CAP`; therefore the reserve's live available liquidity is the intended principal ceiling. This is not a fixed small-dollar borrow cap. The value must come from the same coherent, slot-bound reserve snapshot used by the quote and execution plan.

### Exact two-leg economics

For principal (A), let (Q_A(A)) be the first protocol exact-in output and (Q_B(Q_A(A))) the closing-leg exact-in output. The strategy evaluates:

`net(A) = Q_B(Q_A(A)) - (A + flash_fee(A)) - external_costs_in_loan_mint(A)`

The two DEX quote outputs already include their adapter-modeled swap and transfer fees. Those fees are recorded diagnostically in the fee ledger and must not be subtracted a second time. External network, priority, and Jito costs are converted conservatively into the loan mint.

The selected principal is the best exact-quoted candidate under the configured objective. It is not the largest available principal. A candidate with net profit <= 0 is diagnostic only and must not become a borrow recommendation.

### Recorded Mainnet measurements

The report `docs/reports/MAINNET-LIVE-MEASUREMENT-2026-12-20.md` records:

- CLMM → DLMM at 1,024 WSOL lamports: 1,024 input → 61 after leg A → 1,003 after leg B; repayment 1,025; gross result -22 and net result -5,022 in that measurement.
- The closing leg's simulated output matched the quote, while the minimum-output floor was 16,025. The rejection was therefore the intended repayment + cost + minimum-profit guard, not evidence that slippage should be widened.
- A different DLMM candidate borrowed 94,996,440,669 raw units but had net result -108,171,462 and failed the second swap's slippage guard.
- The canary produced no execution-eligible arbitrage and did not submit an arbitrage transaction.

These measurements are historical snapshots, not current market quotes. They establish that the tested routes were unprofitable or non-executable at those slots; they do not establish current reserve balances or current opportunity availability.

## Root-cause analysis

### 1. Candidate starvation across reserve scales

A ×1.1 ladder has high sample density near the lower bound. If the reserve upper bound is many orders of magnitude larger, the ladder can consume its allocated candidate share around dust-sized amounts. The linear remainder then covers the large middle interval sparsely. This can miss a narrow profitable region and can make the selected candidate look artificially small.

The corrected global generator uses integer-only multiplicative interval splitting:

- Keep both caller endpoints.
- Repeatedly select the interval with the largest upper/lower ratio.
- Split it at the integer geometric midpoint `floor(sqrt(lower * upper))`; use arithmetic bisection when the lower endpoint is zero or the geometric midpoint is not strictly interior.
- Stop at the configured exact-quote budget.
- Reserve a deterministic share of this global grid before dense boundary/segment families consume the budget.
- Preserve interval interiors and protocol breakpoints, and report the complete distinct proposal count separately from the retained/evaluated candidates.

This is a scale-coverage improvement, not a proof of global optimality over every integer in a u64 domain.

### 2. Negative marginal edge and nonlinear price impact

A profitable route requires the full-cycle marginal conversion, after the flash-loan fee, to beat par. Even when the infinitesimal spread passes, finite-size price impact can make the closing output smaller than principal plus fees. DLMM bin transitions, CLMM ticks, variable fees, Token-2022 transfer fees, and integer rounding make the objective piecewise and potentially discontinuous.

Do not replace exact protocol quotes with a constant marginal-rate estimate. Analytical and single-bin formulas are candidate seeds only. Every retained candidate must be re-quoted against the same coherent snapshot through `evaluate_loop`.

### 3. Final auction tip must be included in the closing floor

The sizing-time tip can be replaced by a fresher Jito auction floor at the final gate. If the plan and closing `min_amounts_out` are not repriced after that replacement, the risk admission and on-chain output floor can be based on stale costs. PR #138 now applies the final tip to external costs, reprices the plan, reruns the multi-hop RiskGate, and rebuilds the closing-leg minimum outputs before transaction composition.

### 4. Cost and state completeness

- Unknown flash-loan fee, stale reserve state, missing bin/tick arrays, unsupported Token-2022 extensions, incomplete external-cost valuation, or incoherent snapshots must fail closed.
- Kamino flash fees are reserve-specific; do not substitute a universal percentage for the live reserve fee field.
- A DLMM quote must fully consume the requested input. A partial-fill result is not an executable full-input quote.
- Never loosen the closing minimum-output floor to make a losing route simulate.
- Keep live Mainnet submission disabled. This sizing audit does not authorize production signing or sending.

## Changes in PR #138

Branch: `fix/optimizer-global-coverage-jito-tip-reprice`

- `crates/arb-strategy/src/optimizer.rs`: replace the low-end ×1.1 plus linear-fill grid with integer-only multiplicative interval splitting; reserve global coverage before structural candidate families; report the complete proposal set.
- `crates/arb-strategy/src/graph.rs`: reserve interval-interior capacity before constructing the Bellman coarse grid.
- `crates/arb-executor/src/engine.rs`: reprice using the final Jito tip, rerun RiskGate, and rebuild closing `min_amounts_out`.
- `crates/arb-strategy/src/tx_limits.rs`: regression test for final-tip closing-floor repricing.
- `docs/11-single-bin-flash-loan-sizing.md` and `docs/16-boundary-aware-sizing.md`: document multiplicative global coverage, budget reservation, and the limited meaning of candidate-set completeness.
- CI follow-up: fixed the two lint errors found by GitHub Actions on the original PR head: an overwritten initial `min_amounts_out` assignment in `engine.rs`, and Clippy's `int_plus_one` warning in the grid cardinality check.

## Validation status

The original PR #138 head (`b8f9c9f`) had successful Architecture Boundaries, Transaction Compatibility, DLMM Quote Tests, Security Audit, and Arbitrage Economics workflows. Rust CI failed on the unused initial `min_amounts_out` assignment; Pull Request Validation failed Clippy on `span + 1 <= budget`. Both were corrected on the PR branch.

The updated branch still requires fresh GitHub Actions after these commits. Do not mark the work as fully validated until Rust CI, workspace tests, Clippy with warnings denied, formatting, security, and PR validation all pass on the updated head.

## Recommended next engineering steps

1. Run the updated PR checks; inspect full logs, not just the green/red summary.
2. Add a deterministic synthetic test where a narrow profitable interval lies in the middle of a multi-order-of-magnitude domain and is otherwise starved by structural candidates.
3. Compare bounded optimizer results against exhaustive integer enumeration on small synthetic CPMM, DLMM-bin, and CLMM-tick domains. Assert exact net profit and selected principal, not only candidate presence.
4. Add per-candidate diagnostics: principal raw/UI, reserve ceiling, exact quote outputs per leg, flash fee, network fee, priority fee, final tip, closing min-out, net profit, infeasibility reason, snapshot slot, quote count, and elapsed time.
5. Measure the optimizer by opportunity recall, exact quote count, p50/p95 evaluation latency, and false-positive rate. Do not optimize quote speed by dropping protocol-exact evaluation or snapshot freshness.
6. Run a read-only Mainnet shadow scan over a broad inventory. Record the best positive net candidate only if all external costs are complete; simulate only eligible candidates; keep live submission disabled until separately approved and reconciled.

## External references

- [Kamino Flash Loans — instruction construction and reserve-specific fee](https://docs.kamino.com/build/borrow/multiply/flash-loans)
- [Meteora DLMM SDK — exact-in quote fields and insufficient-liquidity behavior](https://github.com/MeteoraAg/docs/blob/main/developer-guides/dlmm/typescript-sdk/reference.mdx)
- [Meteora DLMM — bin liquidity and active-bin mechanics](https://github.com/MeteoraAg/docs/blob/main/core-products/dlmm/what-is-dlmm.mdx)
- [Jito Bundles — auction ranking and atomic bundle behavior](https://docs.jito.wtf/bundles/)
- [Schwertfeger & Vogt (2026), Arbitrage trading between decentralized and centralized cryptocurrency exchanges](https://doi.org/10.1016/j.jbankfin.2026.107721)
- [He, Yang & Zhou (2025), Arbitrage on Decentralized Exchanges](https://arxiv.org/abs/2507.08302)

## Scope limitation

This audit uses repository code, committed Mainnet measurement reports, PR diffs, GitHub Actions logs, official protocol documentation, and academic research. No Facebook-only/private-group material was accessible or used. No new Mainnet transaction was signed or submitted.
