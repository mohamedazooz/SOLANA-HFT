> Historical / superseded for production sizing (2026-12-15): Bellman route and candidate-budget design described below is no longer used to select principal amounts. Production uses piecewise analytical curve composition from crates/arb-strategy/src/analytical.rs, with one exact quote at the selected amount. See docs/12-analytical-dynamic-loan-sizing.md.

# Bellman Pool Routing and Liquidity-Depth Optimization

## Objective

For a borrow amount A in loan mint m0, select a route and exact swap sequence
that maximizes conservative net profit, not gross price spread:

A* = argmax_A V(m0, A, empty_path)

For a Bellman state (m, a, U, W, C, h):

- m: current input mint.
- a: exact raw token amount currently held.
- U: pools already used (a pool may occur at most once).
- W: mints already visited (intermediate mint cycles are rejected).
- C: union of required on-chain accounts for the route and flash reserve.
- h: remaining hops.

The recurrence is:

V(m,a,U,W,C,h) = max(terminal_net(a), max_e V(m_e, Q_e(a), U+{e}, W+{m_e}, C+accounts(e), h-1))

Q_e(a) is not a spot-rate approximation. It is the selected adapter's exact-input
integer quote from the same SnapshotView, including venue fee rules, protocol
and creator fees, Token-2022 transfer fees, price traversal and rounding.

At a closed cycle, the objective is:

net = final_amount - exact_flash_repayment - ceil(lamport_costs * loan_mint_value_per_lamport)

All decisions are integer arithmetic. Missing or incomplete external-cost
valuation prevents scanner output from exposing an optimal borrow amount.

## State and depth model by pool mechanism

| Mechanism / venue | Depth interpretation | Bellman constraint |
|---|---|---|
| Meteora DLMM (SingleBinLadder) | Directional cumulative input through hydrated non-empty bins / bin arrays; per-bin prices and liquidity | Use the loaded finite ladder as an input-side cap; add exact bin-boundary candidates; exact quote decides feasibility |
| Raydium CLMM (ConcentratedTick) | Directional swap-walk capacity through hydrated initialized tick arrays, with tick crossings changing active liquidity | Use the loaded working-set depth as an input-side cap; expose current tick transition candidate(s); quote exact amount |
| Meteora DAMM-V2 concentrated (ConcentratedRange) | Input required to reach directional sqrt_min / sqrt_max bound | Use the direction-specific finite range as cap and include range-boundary candidate only when exact quote validates it |
| Raydium CPMM and DAMM-V2 compounding (ConstantProduct) | Continuous, asymptotic reserve curve; reserve scale and first-step depth are hints | Never interpret reserve scale as a hard maximum; quote exact candidates |

A depth profile is a hint over the currently hydrated snapshot, not an assertion
about liquidity outside the loaded account set. Missing profiles do not fabricate
liquidity. Finite profiles with unknown/zero absorbable input do not create a
hard cap. Every candidate is validated by quote_exact_in.

## Candidate sizing

The amount search combines:

1. A bounded geometric/linear candidate grid over the borrow domain.
2. first_step_depth hints to sample around local price movement.
3. Adapter-provided cumulative bin/tick/range boundaries for every edge in
   each simple route prefix. A downstream boundary is inverted to a loan-mint
   input amount by integer bisection over exact quotes through the prefix; no
   spot-rate multiplication is used for this conversion.
4. Each mapped boundary contributes its immediate integer neighbours
   (boundary - 1, boundary, boundary + 1), preserving protocol rounding edges.
5. A stratified boundary sampler allocates points across directed pool/path
   groups so a DLMM's large bin count cannot crowd out another pool's tick or
   DAMM range boundary.
6. Exact Bellman route evaluation for every selected amount.

The default search is bounded (128 amount candidates and 128 graph states per
amount in the current scanner). The strategy library accepts explicit budgets.
It reports boundaries seen, sampled, mapped back to the loan mint, rejected
during inversion, path-search states and truncation, as well as retained
loan-mint boundary inputs. The inverse search caches prefix quotes and finds
the threshold within the currently quote-feasible input interval. It assumes
the adapter's exact-in output is monotone over that interval; the final
amount is still re-quoted by the canonical evaluator. It also reports skipped
amount candidates, infeasible inputs, exact quote attempts, depth rejections,
memoized-state hits and graph truncation. A bounded search is
not an exhaustive search of every integer u64 input. If an amount or graph
budget is exhausted, candidate_set_fully_evaluated is false and the scanner
must not mark the amount as globally optimal.

## DEX integration and execution boundary

MultiDexRouter dispatches every depth and quote request using the pool account's
on-chain owner. The Bellman layer therefore consumes one common interface for
Meteora DLMM, Meteora DAMM-V2, Raydium CLMM and Raydium CPMM.

The multi-hop strategy library can evaluate closed cycles up to the configured
hop limit (six maximum). The production transaction composer
(`compose_multi_hop_flash_arb`) builds the full N-hop instruction chain
(borrow → N swaps → repay), the live engine's multi-hop stage
(`run_once_multi_hop`) evaluates and may submit 3..=6-hop routes, and the
scanner simulator (`simulate_multi_hop_plan`) composes and seals the same
N-hop transaction for pre-submission simulation with engine-identical per-hop
min-out floors and intermediate-ATA prerequisites. The 2-pool execution shim
remains only the executor's tracking projection (admission, observability,
pending tracking); it never rewrites the plan's exact totals.

Because Bellman can reverse the order of a two-pool cycle, scanner hydration
discovers quote dependencies for both directions of both pools and loads the union
into one coherent slot snapshot. The selected route is then re-quoted through the
canonical evaluator before any transaction construction path can use it.

## Safety and operational behavior

- No live transaction submission or signing is performed by the scanner.
- Simulation remains controlled by its existing explicit opt-in configuration.
- Quote provenance and required-account digests remain authoritative.
- Account-budget constraints are checked during graph traversal.
- Flash fee, DEX trading/protocol/creator fees, Token-2022 transfer fees, base fee,
  priority fee and Jito tip are not double-subtracted.
- A positive Bellman estimate is not proof of executable profitability until a
  final transaction simulation and fresh-state inclusion test pass.
- Stale oracle data, missing account hydration, price-range errors, quote failures
  or incomplete external-cost valuations remain rejection conditions.

## Current scope

The scanner historically applied Bellman sizing and route order selection to each discovered
candidate route across the configured pool inventory. The strategy graph,
the transaction composer, the live engine's multi-hop stage, and the scanner
simulator all support 2..=6-hop routes; the 2-pool execution shim is only the
executor's tracking projection. The amount candidate set and
graph exploration are bounded, so the result is the best validated result within
the reported search scope, not a mathematical guarantee over all possible inputs,
all unobserved bins/ticks, future state changes, or every possible pool combination.
