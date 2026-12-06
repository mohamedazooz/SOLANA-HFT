# Arbitrage Economics, Multi-Pool Routing & Risk Accounting

## 1. Directed Graph Discovery & Chained Quoting (`crates/arb-strategy/src/graph.rs`)
`RouteGraph` models token mints as vertices and directional pool swaps (`X -> Y` and `Y -> X`) as edges:
- **Cycle Enumeration (`discover_cycles`):** Discovers 2-pool cycles (`X -> Y -> X` and `Y -> X -> Y`) as well as multi-pool cycles (`A -> B -> C -> A`, up to `MAX_ROUTE_HOPS = 6`) starting and ending at `loan_mint`.
- **Non-Repeat Pool Invariant:** A pool pubkey cannot appear more than once in the same cycle; `evaluate_multi_hop_route` explicitly rejects repeated pools or 2-pool loops with `pool_a == pool_b`.
- **Sequential Exact Quoting (`evaluate_multi_hop_route`):**
  Every hop `i` consumes the exact integer `amount_out` returned by hop `i - 1`:
  $$A_1 = Q_1(A_0), \quad A_2 = Q_2(A_1), \quad \dots, \quad A_n = Q_n(A_{n-1})$$
  No additive or linearized spot approximations replace protocol quotes.

## 2. Net Profit & Conservative Cost Conversion
Profitability for both 2-pool `ArbPlan` and multi-hop `MultiHopArbPlan` enforces a single-source `FeeLedger` with zero floating-point arithmetic:
- **Gross Spread:** $\text{gross\_profit\_raw} = A_n - \text{principal} - \text{flash\_origination\_fee}$.
- **Lamport Cost Conversion:** `ExternalCosts` sums `network_fee_lamports + priority_fee_lamports + tip_lamports` via checked `u64` addition and converts lamports into loan-mint raw units via **256-bit ceiling division** (`convert_costs_conservative`). Zero lamports is accepted without a price oracle; non-zero lamports require an explicit `raw_per_lamport` fraction (`None` triggers rejection).
- **Net Profit:** $\text{net\_profit\_raw} = \text{gross\_profit\_raw} - \text{converted\_lamport\_costs}$.

## 3. Non-Convex Sizing Optimization (`crates/arb-strategy/src/optimizer.rs`)
Because DLMM bin steps and dynamic volatility fees introduce non-smooth curves, optimizers never assume unimodality:
- **2-Pool Search (`optimize_loan_amount`):** Combines depth-profile `boundary_candidates`, segment analytic seeds, geometric doubling ladder, uniform grid, and shrinking-step local refinement over `[min_loan_amount, max_loan_amount]`, capped by `depth_utilization_bps` and `depth_safety_bps`. Exposes explicit `min_profitable_input` and `max_safe_input` in `SizingReport`. Active 0%-fee Kamino reserves (`flash_fee_fraction == Some((0, 2^60))`) still receive closed-form warm-start seeds rather than bailing out.
- **Multi-Hop Search (`optimize_multi_hop_loan_amount`):** Performs bounded logarithmic + linear coarse sampling followed by local neighborhood refinement over valid chains, returning `MultiHopSizingReport { plan, min_profitable_input, max_safe_input, evaluated, infeasible }`.

## 4. Composite Ranking & Pre-Execution Risk Gate
- **Deterministic Ranking (`rank_multi_hop_plans`):** Compares `RouteRankingScore` lexicographically by:
  1. Higher `net_profit_raw`
  2. Lower `max_price_impact_bps`
  3. Fewer `total_required_accounts` (V1 64-key / size safety)
  4. Fewer `hop_count`
  5. Newer `snapshot_slot`
- **Risk Gate (`RiskGate::admit` & `RiskGate::admit_multi_hop`):**
  - Verifies active `KillSwitch` is disarmed, snapshot slot freshness (`view.coherent`), `pool_a != pool_b` / unique hop pools, `net_profit_raw >= min_net_profit_raw`, `loan_amount <= max_loan_amount`, `total_required_accounts`, and sums all `FeeLedger` entries per `FeeComponent` (`PriorityFeeLamports`, `JitoTipLamports`) so split ledger entries cannot evade fee caps.
- **Exposure Release (`apps/bot/src/pending.rs`):** `PoolExposureLedger` reservations are acquired before live dispatch and explicitly released via `release()` on terminal landed or failed settlement.
