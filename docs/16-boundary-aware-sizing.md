> **Superseded for production principal selection (2026-12-15):** the candidate-grid/BAMOS workflow below is retained as historical design and compatibility API context only. Production two-pool, scanner, and multi-hop execution now use the analytical solver and one selected-size exact quote. Do not re-enable grid, binary-search, or local-refinement sizing in production. See docs/12-analytical-dynamic-loan-sizing.md.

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
the swap direction. For each non-empty bin it derives the fee-free input needed
to consume that bin's output-side liquidity, using checked integer arithmetic
and ceiling division, then emits the cumulative input threshold.

The existing SDK remains authoritative for:
- exact-in output and protocol fees;
- dynamic fees and rounding;
- Token-2022 transfer-fee behavior;
- actual account traversal and instruction account metas.

The boundary walker does not synthesize missing arrays. If a required array is
not in the snapshot, the walk stops at the known hydrated range. Account
discovery/convergence must hydrate the required working set before quoting.

### Raydium CLMM

The adapter currently exposes the first adjacent tick transition (not necessarily a liquidity-changing initialized tick) using its
existing exact tick math and `PoolDepth::first_step_depth`. It deliberately does
not synthesize deeper tick boundaries. Extending this to every initialized tick
requires exposing each transition from the existing swap-step walker with
quote-parity tests; until then the global grid and exact quote remain the
fallback.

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

## Production status (2026-12-15)

The BAMOS candidate-grid design below is now historical/compatibility context.
Production two-pool, scanner, and multi-hop principal selection call
crates/arb-strategy/src/analytical.rs through the engine and graph entry points.
The current path composes exact adapter-provided rational segments, solves the
derivative and cost-regime boundaries, and obtains one selected-size quote.
The older bounded candidate APIs and BAMOS helpers remain for tests and
backward compatibility only; they must not be reintroduced into production
principal selection.

A route is not declared globally optimized outside the hydrated curve domain.
Missing or unsupported fee/liquidity state fails closed. Final selected-size
quotes, measured transaction costs, risk admission, sealing, and simulation
remain authoritative.
