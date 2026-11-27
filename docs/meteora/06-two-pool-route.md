# Two-Pool Route

1. Select pools with compatible X/Y mints and opposite directions.
2. Build a coherent snapshot of both pairs, reserves, required bins, bitmap extensions, mints and fee/clock state.
3. Quote Pool 1 exact-in X→Y.
4. Feed actual net Y output into Pool 2 exact-in Y→X.
5. Calculate final X and all costs.
6. Optimize size over legal bounds and bin boundaries.
7. Verify Kamino reserve liquidity and loan terms.
8. Compose borrow → swap 1 → swap 2 → repay in one transaction.
9. Validate and simulate final compiled message.
10. Risk gate; only approved executor may submit.
