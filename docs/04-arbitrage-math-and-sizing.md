# Two-Pool DLMM Arbitrage Math

For borrowed raw amount A of mint X:
1. Quote Pool 1 exact-in: X→Y.
2. Use the actual net Y output as Pool 2 input.
3. Quote Pool 2 exact-in: Y→X.
4. Subtract principal, Kamino fee and all external costs.

`net_X = final_X - principal_X - kamino_fee_X - network_cost_X - priority_fee_X - tip_X - other_costs_X`

Convert costs conservatively into X using coherent quotes. If a cost cannot be valued, reject rather than omit it.

DLMM is bin-based, not a constant-product pool. A quote walks bins in direction order, applies bin price/liquidity and current base/variable fee rules, and accounts for pool mode and Token-2022 transfer effects.

Optimize:
`A* = argmax_A net_X(A)`
subject to reserve liquidity, pool depth, available bin arrays, max impact, token compatibility, transaction account/CU/size limits and repayment.

Do not assume smoothness or unimodality: bin boundaries and dynamic fees create discontinuities. When an adapter reports real swap-direction capacities, size at those inverted breakpoints and refine with at most eight integer quotes inside one certified neighbor interval. Exact `quote_exact_in` remains the admission number. A constant-product reserve is not an interior breakpoint and is not a loan cap. Compare candidate search against exhaustive reference search on small test domains.

All values are raw integer units with checked/wide intermediates and protocol-exact rounding. No floating point in execution decisions.
