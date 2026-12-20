> **Production principal selection:** when `DexAdapter::swap_boundary_capacities` reports real breakpoints, `optimize_loan_amount_with_tip` and `optimize_multi_hop_loan_amount_scored` invert them with `quote_exact_in`, reject a fee-adjusted marginal rate at or below par before any profit quote, evaluate those points, and run at most eight integer golden-section quotes inside one certified neighbor interval. The winner is quoted again. `Unknown` is not a profitable marginal pass. Routes with no real interior breakpoint keep the existing bounded exact-quote search. This is not a latency guarantee, and the hop limit stays `MAX_ROUTE_HOPS` (6). Orca Whirlpools and Pump.fun are not registered: their program math is not pinned to a differential test in this tree. See docs/12-analytical-dynamic-loan-sizing.md for the continuous-curve solver that still runs when no interior breakpoint exists.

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
3. Discrete liquidity-boundary candidates and their adjacent integer amounts.
4. Interior segment probes plus a per-segment closed-form CPMM × DLMM estimate
   when leg A is CPMM, leg B is DLMM, and the live flash-fee fraction is known.
5. The existing global geometric/linear candidate grid.
6. Local refinement around the current best amount.

The optimizer keeps a hard evaluation budget. Segment-analytic hints and raw
boundary hints each receive at most one third of that budget and are sampled
evenly when the hydrated route exposes more candidates than can be evaluated.
The global grid remains in the candidate set as a coverage backstop.

Only a finite discrete depth on leg A is used as a sizing cap. A CPMM reserve
scale is not a maximum input (the curve is asymptotic), and converting leg-B
depth into a hard loan cap using only leg A's marginal rate can understate the
input required after price impact. Leg-B depth therefore creates candidates,
not a hard cap.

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
- Boundary candidates are sampled within a fixed budget share.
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
(`optimize_multi_hop_loan_amount_scored`, used by the scanner) select the
principal from those inverted breakpoints, then at most eight integer
golden-section quotes inside the open interval between the best point's
evaluated neighbors. Real breakpoints are the discontinuities: refinement does
not require `analytic_curve_profile` to exist or to be marked complete.
The selected amount is quoted again with
`quote_exact_in`. Tip sizing stays `dynamic_tip_lamports` plus
`clamp_tip_to_floor` on the executor admission path; the strategy score uses
the same profit-share bps, floor, and cap already configured for dynamic tips.

Routes with no real interior breakpoint, including CPMM and DAMM v2 compounding,
still use the existing bounded exact-quote search. The analytical solver remains
available for callers that ask for it directly. A marginal `Reject` aborts
before profit quotes. `Unknown` does not increment the marginal-pass counter
and does not by itself authorize a profit claim.

Orca Whirlpools and Pump.fun are not registered in `apps/bot/src/universe.rs`.
This tree does not pin their program or SDK at a revision with a differential
quote test, so neither adapter quotes. No mainnet transaction is submitted by
this sizing layer.

A route is not declared globally optimized outside the hydrated curve domain.
Missing or unsupported fee/liquidity state fails closed. Final selected-size
quotes, measured transaction costs, risk admission, sealing, and simulation
remain authoritative.
