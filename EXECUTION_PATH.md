# Execution Path — Canonical Hot Path (verified)

This documents the **actual implemented** pipeline, traced through source in
this session. Detailed per-stage references live in `docs/01-architecture.md`,
`docs/13-parallel-pipeline.md`, `docs/20-phase-e-performance-engineering.md`;
this file is the verified top-level map.

## Two execution surfaces

1. **Engine (`bot` binary)** — continuous, event-driven, simulation-first.
   Ingestion → incremental state → risk gate → plan → simulate → submit →
   reconcile.
2. **Scanner (`scan_multi`)** — on-demand deep evaluation of candidate routes
   with full dependency discovery, analytical piecewise-curve sizing, and
   optional simulation (`SCAN_SIMULATE=1` + `SCAN_SIMULATION_PAYER`).

Both surfaces share one quoting surface (`DexAdapter::quote_exact_in`), one
cost model (`arb-strategy::costs` + `ExternalCosts`), and one transaction
composer (`arb-tx`). Note on sizing surfaces: 2-pool `loop_eval.rs` and
`cu_probe.rs` call `arb-strategy::optimizer::optimize_loan_amount_with_tip`,
while multi-hop `engine.rs` and `scan_multi/evaluation.rs` (including 2-pool
scanner routes) call `arb-strategy::graph::converge_multi_hop_tip_with_sizing_scored_and_impact_limit`.
Both run bounded multi-size exact-quote searches seeded by analytical/boundary
candidates (the single-shot `optimize_analytical_route` API exists in
`arb-strategy::analytical` and is invoked as a seed, not as the sole decision
maker).

## Engine cycle (apps/bot/src/cycle.rs)

```
WebSocket account notifications (sharded, deduped, write-versioned)
  → dirty-key index → dirty loops (full sweep every 16 cycles / ≤8 loops / all-dirty)
  → per dirty loop:
      build_loop_accounts (bootstrap keys: reserve, loan mint, pools, mints, WSOL reserve)
        ├─ incoherent snapshot → defer; batch HTTP hydration of missing/optional keys
        ├─ discovery (DexAdapter::discover_account_keys) → pool_bundle_cache
        │    (fingerprint-gated) → register_loop_keys → subscribe new keys → defer
        └─ coherent → FlashArbAccounts
  → sizing + preflight cost model (base fee + tip; Measured mode uses the configured maximum v1 priority-fee bound at the 1.4M CU ceiling)
  → compose (arb-tx, Transaction V1 seal)
  → simulate (measured-CU probe; tune the CU limit)
  → measured priority-fee repricing (route samples × final CU limit)
  → final net-profit + RiskGate admission; recompute min-out
  → rebuild + re-simulate exact final-fee V1 message when fee changed
  → policy gate (Shadow default; live requires explicit authorization chain)
  → submit (standard RPC or Jito bundle; SubmissionJournal WAL before send)
  → landing tracking (processed/confirmed/finalized/expired)
  → reconcile_finalized_transaction → RealizedPnlLedger (immutable record)
```

Key invariants verified in code:
- A loop never quotes until **all** discovered required keys are coherent in
  the store (incoherence defers, never proceeds on mixed slots).
- New subscriptions defer quoting until WebSocket evidence arrives (no
  quote-on-HTTP-only state).
- Fees-only failure accounting: a failed transaction settles base fee +
  priority fee + tip with zero residual profit postings (`costs.rs` tests).
- Measured-mode route ranking is conservative, not submission eligibility:
  it includes the configured maximum v1 priority-fee bound at the protocol
  1.4M CU ceiling. After simulation, the final fee is re-priced from retained
  route samples at the tuned requested-CU limit and must pass the full
  net-profit/RiskGate checks before signing. Post-measurement floor rejection
  logs its measured fee and net-profit values; a changed fee causes the
  rebuilt final V1 message to be simulated again.

## Scanner evaluation (apps/bot/src/scanner/scan_multi/evaluation.rs)

```
Candidate (closed cycle, 2..=6 hops, distinct pools)
  → validate_candidate_route (continuity + duplicate-pool rejection)
  → coherent bootstrap snapshot (reserve, mint, pools, clock)
  → two-pass dependency discovery: both directions of every hop, before and
    after optional bitmap/tick-array hydration; pool-unchanged checks between passes
  → Kamino reserve validation (mint match, status, emergency mode, flash-loan
    fee enabled, available liquidity ≥ configured MIN_LOAN_AMOUNT)
  → external costs (base fee, priority fee from getRecentPrioritizationFees
    percentile with cache + negative cache, Jito tip policy incl. dynamic
    profit-share bps, lamport→loan-mint valuation with conservative fallbacks)
  → piecewise rational curve composition and analytical derivative roots
  → route selection: one selected-size exact quote per route; no amount grid,
    repeated principal probing, or local size refinement
  → execution: re-solve the winning route analytically, quote its selected
    amount once, then apply final fee/risk/min-out/simulation gates
  → Measured CU: route-ranking uses the configured maximum v1 priority-fee
    bound at 1.4M CU; the final requested-CU fee is re-priced after
    simulation and re-admitted before any submission
  → continuous-model maximum is reported only within a certified liquidity
    domain; exact quote validates the selected raw amount, not every rounding plateau
  → optional simulation (SCAN_SIMULATE) → JSON report + monitored account keys
```

## Transaction shape (arb-tx, Transaction V1)

```
[Transaction V1 message config: compute_unit_limit + absolute priority_fee_lamports]
[ix 0] Kamino flash borrow (reserve, receiver ATA, amount)
[ix 1..N] N swap legs (adapter-composed, full account metas;
          hop i reads hop i-1's output ATA, closing leg writes the loan ATA)
[ix N+1] Kamino flash repay (principal + origination fee, exact)
[Jito bundle mode: tip transfer + jitodontfront guard]
```

The composer (`compose_multi_hop_flash_arb`) and the live engine multi-hop
stage (`run_once_multi_hop`, 3..=6 hops) share this shape; the 2-hop
`compose_flash_arb` is the specialization used by the configured 2-pool loops.
The scanner simulator (`simulate_multi_hop_plan`) composes and seals the same
N-hop transaction for pre-submission simulation, with engine-identical
per-hop min-out floors and intermediate-ATA prerequisites.

Atomicity: repay-or-revert is enforced by the Kamino program (flash repayment
invariant), not by off-chain logic; the composer's job is exact repayment
amounts (principal + SF-exact origination fee, A7 parity) and correct account
ordering. Minimum-output constraints come from the risk gate slippage bounds.

## Observed states and their meanings (no overclaiming)

| State | Meaning |
|-------|---------|
| `no_positive_size_after_modeled_costs` | No evaluated size was net-positive |
| `positive_estimate_costs_incomplete` | Positive quote but some cost input unconfigured — **not** executable evidence |
| `positive_candidate_requires_simulation` | Fully costed; simulation is the next required proof |
| `positive_candidate_simulation_passed` / `_failed` | Simulation result (not a landed tx) |
| simulation `skipped/not_configured/not_requested` | Explicit reasons, never fabricated |


## Analytical dynamic principal sizing

Two-pool and multi-hop sizing now compose adapter-supplied fee-adjusted Mobius curve segments from the coherent snapshot and solve the first-order condition for maximum modeled net profit. Kamino's available reserve liquidity and max(proportional fee, minimum fee) are part of the bound/objective. Dynamic Jito profit-share is partitioned into no-tip, minimum, proportional, and capped regimes; the proportional branch changes the derivative rather than being charged only after sizing.

There is no multi-size quote search. The solver returns one principal, the route performs one selected-size quote, and the normal execution path still seals and simulates the final transaction and rechecks fee-ledger/risk/net-profit gates. Unsupported fee models or a profile that ends while marginal profit is still positive are rejected. Amount-dependent CU changes remain a post-selection final-fee gate and can reject the selected optimum; the engine does not probe another loan size.

See docs/12-analytical-dynamic-loan-sizing.md for equations, adapter coverage, fail-closed cases and sources.
