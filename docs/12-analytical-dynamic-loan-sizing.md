# Analytical Dynamic Loan Sizing

> **Implementation status (verified 2026-12-26):** `arb-strategy::analytical::optimize_analytical_route`
> is implemented and unit-tested, **but it is not the sole production sizing path**.
> In production, `arb-executor/src/loop_eval.rs` (`optimize_loan_amount_with_tip`),
> `arb-executor/src/engine.rs` (`converge_multi_hop_tip_with_sizing_scored_and_impact_limit`),
> and `apps/bot/src/scanner/scan_multi/evaluation.rs` (`converge_multi_hop_tip_with_sizing_scored_and_impact_limit`)
> all run bounded multi-size **exact-quote** searches with pure-integer log-space
> geometric grids, liquidity-boundary candidates, analytical seeds, and local
> refinement (shrinking-step hill climbing in `optimizer.rs`; multi-peak
> segment-signature-guarded integer Golden Section search in `graph.rs`).
> The analytical solver acts as a **candidate seed generator** (and standalone
> API), never bypassing exact integer quoting.

## Objective

Choose one principal amount from the current coherent pool snapshot by maximizing modeled net route profit. Production sizing does not build a candidate-amount ladder, issue quotes at alternative amounts, run a grid, or refine a quote-derived interval. After the derivative solve, the ordinary protocol quote is requested once for the selected principal; transaction composition and simulation remain the final execution gates.

This is a maximum over the explicitly represented curve and cost model, not a guarantee of realized profitability.

## Per-hop curve

Each adapter may expose contiguous, fee-adjusted curve segments:

\[
y(x)=y_0+\frac{p(x-x_0)}{1+(x-x_0)/R},
\]

where x0,y0 are cumulative raw input/output at the segment start, p is the fee-adjusted marginal output/input rate, and R is the virtual input reserve. The limit where R tends to infinity is a linear fixed-price segment (DLMM bin).

The adapter provides gross input capacity and net output capacity. Input-side fees increase gross input; output-side fees reduce net output. Transfer fees or path-dependent fees are unsupported unless their exact behavior is represented by further segments.

Each segment is a fractional-linear (Mobius) transform. The engine composes transforms in route order:

\[
F(A)=\frac{aA+b}{cA+d},\qquad F'(A)=\frac{ad-bc}{(cA+d)^2}.
\]

The route is partitioned only at analytical preimages of pool segment boundaries. For each interval, the derivative equation is solved directly; integer floor/ceil around the root and exact segment endpoints are compared. Those are mathematical breakpoints, not trial quotes.

## Flash-loan and tip economics

The route's gross profit after repaying the flash loan is

\[
G(A)=F(A)-A-L(A),\qquad L(A)=\max(\phi A,L_{\min}).
\]

Kamino's proportional rate, one-raw-unit minimum (unless the rate is zero), and available reserve liquidity are read from the same coherent reserve snapshot. The principal is also capped by configured risk bounds. The minimum-fee crossover splits the objective into two exact derivative regimes: a fixed-fee interval with repayment slope 1, and a proportional-fee interval with slope 1 + phi.

Fixed network/base fees and a fixed priority-fee estimate are included in the objective but do not move its maximizer while constant over the represented route interval. Configured Jito profit-share is evaluated on post-repayment gross profit G(A), matching ArbPlan::gross_profit_raw and the engine's dynamic-tip calculator. In the uncapped proportional branch, with alpha = tip bps / 10,000,

\[
N(A)=(1-\alpha)G(A)-C_{fixed},
\]

so the stationary principal is the same as the stationary point of G(A):

\[
F'(A)=1+\phi
\]

when the proportional flash-fee regime is active (or F'(A)=1 in the minimum-fee regime). The proportional share scales the derivative by a positive constant; it does not change the root. Minimum-tip and maximum-cap branches subtract constants, so they also share the same stationary root. Their transition points are handled separately: the solver solves post-flash gross-profit threshold equations and compares the mathematical interval endpoints and stationary roots. This remains one analytical solve, not trial quotes. The selected amount is then valued with the exact integer tip conversion and final route quote. The multi-hop route-ranking stage and read-only CU probe use the same analytical sizing API; they do not run a separate coarse candidate search.

## Safety and completeness rules

- Every profile must start at input/output zero, have contiguous segment boundaries, positive coefficients, and non-increasing marginal output rates.
- A profile with insufficient hydrated depth is rejected when marginal profit is still positive at its last known boundary. It is not treated as a global optimum.
- A DEX adapter returning no profile rejects that route for analytical sizing. There is no hidden fallback to amount probing.
- Dynamic or volatility-dependent fee models and Token-2022 transfer-fee mints are rejected unless their exact amount-dependent behavior is represented.
- The final selected-size route quote, fee ledger, risk admission, message sealing and simulation remain authoritative. A quote or simulation below the minimum net-profit gate is rejected before signing/submission.

## Adapter coverage in this change

| Adapter / pool model | Analytical profile | Coverage and restrictions |
|---|---|---|
| Raydium CPMM | One rational constant-product segment | Creator fee is modeled on its configured input/output side; Token-2022 transfer fees fail closed. |
| DAMM v2 | CPMM compounding curve or one bounded concentrated-range segment | Tracked-amount compounding pools and single-range concentrated pools with supported time-scheduler fees only; dynamic fees and Token-2022 transfer fees fail closed. |
| Raydium CLMM | Piecewise initialized-tick segments | Static trade fee only. Walks hydrated initialized ticks and applies each liquidity_net transition. Dynamic fees, Token-2022 transfer fees, limit orders, missing tick arrays, and truncated coverage fail closed unless a global maximum is already proven within the represented domain. |
| Meteora DLMM | Hydrated fixed-price bins | Variable-fee and transfer-fee cases fail closed. Unloaded bins/limit-order liquidity are not assumed; if the optimum needs more depth, reject. |

There is currently no analytical adapter profile for Orca Whirlpools or Raydium AMM v4 in this repository; such routes fail closed rather than inheriting an incorrect CPMM formula.

## Cost-model boundary

The analytical derivative accounts for represented swap fees, Kamino's proportional/minimum flash fee, fixed external costs, and bounded Jito profit-share.

**Measured-CU caveat:** when the executor is configured for measured CU limits, the initial size is solved with a provisional zero priority fee so the candidate can reach simulation instead of being rejected by the configured CU ceiling. After the selected transaction is simulated and its requested CU limit is finalized, the executor reprices the priority fee from the retained RPC samples, updates the fee ledger, re-runs profit/risk admission, and re-seals/re-simulates if the fee changed. This is a safety gate, not a second sizing pass. Since bin/tick traversal can change the transaction's requested CU limit, the preflight principal is **not proven to maximize final post-measured-CU net profit** when CU usage varies with amount. If final costs breach the profit floor, the plan is rejected before signing/submission; the engine does not try another amount. Proving a final measured-CU global maximum without amount probing would require a certified per-segment CU schedule or an amount-independent requested CU budget.

The continuous-model proof flag certifies the continuous rational objective over the requested risk domain or fully modeled feasible-liquidity domain. It does not claim exhaustive optimality across every integer raw-unit quote-rounding plateau. The final exact protocol quote validates the selected amount, and simulation validates the final transaction; neither is represented as a proof of all discrete amounts. This is a modeled optimum, not a profitability guarantee.

## Research and upstream references

- Closed-form multi-pool CPMM arbitrage reference implementation: https://github.com/alizerin-jeff/analytic-arbitrage
- Raydium constant-product formula and rounding: https://docs.raydium.io/algorithms/constant-product
- Meteora DLMM formulas and fee model: https://docs.meteora.ag/core-products/dlmm/formulas
- Meteora DLMM bin/quote SDK source: https://github.com/meteoraag/dlmm-sdk/blob/1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1/commons/src/extensions/bin.rs
- Flashbots flash-loan arbitrage tutorial: https://docs.flashbots.net/flashbots-mev-share/searchers/tutorials/flash-loan-arbitrage/simple-blind-arbitrage
- Cyclic arbitrage and optimal trading strategies (Wang et al., 2021): https://arxiv.org/abs/2105.02784
- Solana fee structure and requested-CU priority-fee formula: https://solana.com/developers/docs/core/fees/fee-structure
- Solana account-scoped priority-fee samples: https://solana.com/developers/docs/rpc/http/getrecentprioritizationfees
- Jito bundle auction and reward-per-compute-unit ranking: https://docs.jito.wtf/bundles/
- Raydium CLMM single-tick and multi-tick swap math: https://github.com/raydium-io/raydium-docs-v1/blob/main/products/clmm/math.mdx
- Research on general AMM arbitrage optimization: https://arxiv.org/html/2502.08258v1

The CPMM closed form is valid for constant-product curves; it is not silently generalized to tick/bin liquidity. CLMM and DLMM are represented as piecewise curve segments with explicit coverage limits.

The public alizerin-jeff/analytic-arbitrage implementation is a useful independent cross-check: it composes n-hop constant-product swaps as linear-fractional maps and derives a closed-form input in O(n), while citing Wang et al. (2021) as prior research. This implementation generalizes that structure to piecewise linear DLMM bins and concentrated-liquidity intervals, using exact rational coefficients and fail-closed coverage checks rather than floating-point reserve products or a finite search budget.
