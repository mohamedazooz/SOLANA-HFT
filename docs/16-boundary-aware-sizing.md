> **Production principal selection:** `optimize_loan_amount_with_tip` and `optimize_multi_hop_loan_amount_scored` reject a fee-adjusted marginal rate at or below par before any profit quote. Search covers the full caller domain. When `DexAdapter::swap_boundary_capacities` reports real breakpoints, those inverted amounts, both integer neighbors, and interior interval samples are candidate seeds together with the bounded exact-quote grid. Search ranks quoted sizes by full-cycle net profit after all swaps, the flash fee, network/priority costs, and candidate-specific dynamic Jito tip. The first swap's output is only the input to the second swap; it is not the sizing objective. A proven continuous segmented-curve maximum is added as an exact-quote seed when coverage supports it; final principal selection still uses the best exact-quoted net profit. `OPTIMIZER_CANDIDATES=0` retains the adaptive budget, clamped to 512; this repository's `.env` explicitly sets 2048 for execution. The scanner has its separate `SCAN_MAX_LOAN_SIZE_EVALUATIONS=2048` budget. Landing probability remains an admission and cross-route ranking signal; it cannot replace the highest-net principal with a lower-net EV winner. EV cannot override a failed profit floor. Depth is a reported hint and a candidate source, not a search ceiling and not the objective. `Unknown` is not a profitable marginal pass. This is not a latency guarantee, and the hop limit stays `MAX_ROUTE_HOPS` (6). Orca Whirlpools and Pump.fun are registered. Orca uses `orca_whirlpools_core` 2.1.1; Pump uses the official bonding-curve formulas. Adaptive-fee Whirlpools and dynamic tick arrays stay fail-closed. See docs/12-analytical-dynamic-loan-sizing.md for the continuous-curve solver that callers can still request directly.

# Boundary-Aware Sizing (BAMOS)

Status: implementation in progress; advisory candidate generation only.
The protocol quote and `evaluate_loop` remain the sole authority for feasibility
and net profit. No candidate generated here is considered executable until it
passes the exact integer quote path on the same coherent snapshot.

## Motivation

Historical motivation: DLMM and CLMM liquidity is piecewise. A global geometric/linear grid can miss
narrow profitable regions around a bin or tick transition. The optimizer now
combines:
1. Domain endpoints.
2. The existing single-bin closed-form estimate (only when its flash fee is
   known exactly as a fraction).
3. Discrete liquidity-boundary candidates and both integer sides of each
   breakpoint inside the caller bounds.
4. Interior interval samples at 1/4, 1/2, and 3/4 of each interval between
   consecutive sorted points, capped per interval and globally, plus a
   per-segment closed-form CPMM × DLMM estimate when leg A is CPMM, leg B is
   DLMM, and the live flash-fee fraction is known. Interval interiors keep a
   reserved evaluation-budget share separate from breakpoint neighbors.
5. When both legs are constant-product, neither pool is DAMM v2, both
   adapters publish a single fee-folded CP curve, and the live flash-fee
   fraction is known, the fee-aware two-pool CPMM optimum and its integer
   neighbors. Pool trading fees stay inside the adapter curves. The
   proportional flash fee moves the seed; a fixed network fee does not.
   Overflow or missing state skips the seed. DLMM, CLMM, DAMM, and mixed
   routes never take this seed.
6. An integer-only multiplicative global grid over the full
   `[min_loan_amount, max_loan_amount]`. It repeatedly splits the interval
   with the largest upper/lower ratio at its integer geometric midpoint,
   retaining both endpoints. It is bounded by the exact-quote budget and does
   not imply exhaustive evaluation of every integer principal.
7. Local refinement around the current best amount, then a re-quote of the
   winner.

The optimizer keeps a hard exact-quote evaluation budget. Domain endpoints stay in
the set. The global multiplicative grid receives a deterministic reserved
share before interval, segment, and boundary families are admitted. Remaining
capacity is then allocated to interval interiors and structural candidates;
unused reserved capacity is filled deterministically. The report counts the
complete distinct proposal set, not only retained candidates, so
`skipped_by_budget` and `candidate_set_fully_evaluated()` remain truthful.
A fully evaluated candidate set means every generated proposal was quoted; it
does not prove the global optimum over every integer in the caller domain.

A finite discrete depth on leg A is reported as `depth_capped_max` when it is
narrower than the caller's maximum. Utilization and safety bps may shrink that
hint. They do not prevent evaluating sizes above the hint, and they do not
clip `max_safe_input`. A CPMM reserve scale is not a maximum input (the curve
is asymptotic), and converting leg-B depth into a hard loan cap using only
leg A's marginal rate can understate the input required after price impact.
Leg-B depth therefore creates candidates, not a hard cap.

## Boundary source contract

`DexAdapter::depth_boundaries` is optional and must use only the supplied
`SnapshotView`. Values are cumulative raw input-mint units in the requested
swap direction. Returning `None` means the adapter cannot provide a reliable
boundary ladder; it does not reject the pool or disable exact quoting.

### Meteora DLMM

The adapter walks the already hydrated `BinArray` set from the active bin in
the swap direction. `swap_boundary_capacities` returns the cumulative gross
input of the active bin and the next bins, using the same per-bin volatility
update as `commons::quote_exact_in` (dlmm-sdk rev `1532e540`). A limit-order
bin does not erase the bins before it. When the analytical curve refuses the
pool because order liquidity is present, the boundary walk still prices each
bin with that fee schedule: market-maker inventory, then the processed order,
then the open order, each rounded up the way the pinned quote rounds. The
analytical curve itself stays fail-closed for that pool. The older
`depth_boundaries` ladder remains a hint and is not the four-boundary source.

The existing SDK remains authoritative for:
- exact-in output and protocol fees;
- dynamic fees and rounding;
- Token-2022 transfer-fee behavior;
- actual account traversal and instruction account metas.

The boundary walker does not synthesize missing arrays. If a required array is
not in the snapshot, the walk stops at the known hydrated range. Account
discovery/convergence must hydrate the required working set before quoting.

### Raydium CLMM

`swap_boundary_capacities` returns the cumulative input of the next four
initialized-tick steps. Fixed-fee pools use the analytical tick walk's segment
ends. Dynamic-fee pools, which that curve refuses, record the same totals from
the quote walk and stop at a limit-order tick instead of failing the whole
hint. `depth_boundaries` still exposes only the first adjacent step. The exact
quote remains authoritative.

### Concentrated-range pools (Meteora DAMM v2)

DAMM v2 non-compounding collect-fee modes use a bounded sqrt-price range and
liquidity parameter, not Raydium-style initialized tick arrays. They are
classified as `ConcentratedRange`, not `ConcentratedTick`. The range endpoint
is a finite depth boundary for the current snapshot, but it does not imply
that CLMM tick-array discovery or crossing rules apply.

### Raydium CPMM and Meteora DAMM v2 compounding mode

These use constant-product curve math for sizing, but they do not share a fee
model. CPMM is continuous and does not expose discrete bin/tick boundaries.
Its existing marginal/depth profile and analytical warm start remain
applicable. DAMM v2 compounding mode also uses constant-product curve shape,
but its scheduler/dynamic fee pipeline remains entirely in its own adapter.

## Optimizer correctness changes

- Local refinement re-reads the current best amount after every improvement.
- Analytic and boundary candidates are ordered before global-grid fill, so they
  cannot be silently starved by ascending sort order.
- Interval interior samples keep a reserved budget share separate from
  breakpoint neighbors.
- Boundary candidates are sampled within a fixed budget share.
- A two-pool CPMM closed-form amount is a candidate only, and only on
  constant-product pairs with known live fees.
- An unavailable flash-loan fee fraction no longer becomes a zero-fee
  assumption. Single-bin and per-segment closed-form estimates are skipped;
  exact `FlashLoanTerms` remain required by `evaluate_loop`.
- The existing exact integer `evaluate_loop` path and memoization are retained.

## Validation requirements

Before enabling any live path, run:
- `cargo fmt --check`
- `cargo check --workspace --all-targets`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace --all-targets`
- differential quote tests against the pinned official SDK/source revision;
- property tests comparing candidate search with exhaustive enumeration on
  bounded synthetic ladders;
- hydrated multi-bin and missing-account fault-injection tests;
- shadow soak with landing and finalized balance reconciliation.

This change does not establish profitability or mainnet landing performance.

## Production status

When adapters report real capacities, production two-pool sizing
(`optimize_loan_amount_with_tip`) and multi-hop sizing
(`optimize_multi_hop_loan_amount_scored`, used by the scanner) invert those
breakpoints, add both integer neighbors, sample interval interiors, and add
them to the bounded exact-quote candidate set over the full caller domain.
Search selects the candidate with the highest net profit after all modeled
fees, including the dynamic Jito tip. When a landing probability is known
(`LandingTracker` for the candidate bid, otherwise `landing_prior_bps`), the
executable size among candidates with scored net `> 0` is the EV winner of
the best `K = min(8, evaluated)` sizes, with scored net as the tie-breaker.
EV cannot select a non-positive net, and it cannot override a failed profit
floor. If neither probability source is available, the max-net winner is
kept. A depth boundary is kept only when its exact quote beats every other
evaluated size on the active objective. Negative or zero scored nets
remain diagnostic: `profitable_loan_amount()` stays `None` unless
`best_net_after_fees > 0`.
When both hops publish a monotone analytical curve, the first leg is a
linear DLMM ladder, and the second leg is a hyperbolic CLMM ladder, the
marginal stepper adds its closed-form crossing to that candidate set.
The crossing uses the segments' own fee-adjusted rates and the live flash
fee. `quote_exact_in` remains the admission number. A missing curve, a
non-zero margin, or an incomplete ladder leaves the other candidates in
place.

The selected amount is quoted again with
`quote_exact_in`. Tip sizing stays `dynamic_tip_lamports` plus
`clamp_tip_to_floor` on the executor admission path; the strategy score uses
the same profit-share bps, floor, and cap already configured for dynamic tips.
A hop that returns zero output is infeasible, matching Raydium CLMM
`TooSmallInputOrOutputAmount`.

Routes with no real interior breakpoint, including CPMM and DAMM v2 compounding,
use the same bounded exact-quote search. The analytical solver remains
available for callers that ask for it directly. A marginal `Reject` aborts
before profit quotes. `Unknown` does not increment the marginal-pass counter
and does not by itself authorize a profit claim.

Orca Whirlpools and Pump.fun are classified when their program ids appear in inventory. Orca quotes use `orca_whirlpools_core` 2.1.1. Pump quotes use the official bonding-curve formulas.
This tree does not pin their program or SDK at a revision with a differential
quote test, so neither adapter quotes. No mainnet transaction is submitted by
this sizing layer.

A route is not declared globally optimized outside the hydrated curve domain.
Missing or unsupported fee/liquidity state fails closed. Final selected-size
quotes, measured transaction costs, risk admission, sealing, and simulation
remain authoritative.

## CLMM-then-DLMM candidate

`solve_clmm_to_dlmm` is an advisory size for buying the mid mint on CLMM and
selling it on DLMM. It is not wired into the scanner and it is not a quote.

The walk stops when `r_clmm * r_dlmm = 1 + f_fl`. With both prices in raw Y
per raw X, a token0 CLMM input, and a DLMM sale of Y for X, the CLMM price
stops at `P_bin * (1 + f_fl) / (gamma_clmm * gamma_dlmm)`. At bin price 4,
30 bps on both legs, and a zero flash fee, that price is `4 / 0.994009`.
The bin price itself is past the stop.

CLMM fees use denominator `1_000_000`. Each DLMM bin carries its own total
fee over `1_000_000_000`; a missing fee rejects the route. The flash fee is
inside the stop. The Jito tip stays outside and is subtracted only after it
is valued in the profit mint. Both mint orientations are accepted when the
two pools share the same two mints. A dynamic-fee CLMM pool, a limit-order
bin, zero liquidity, or a zero price is rejected. The caller must still
re-quote the candidate with `quote_exact_in` on the same snapshot.
