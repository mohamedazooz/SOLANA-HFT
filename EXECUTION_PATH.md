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
   with full dependency discovery, Bellman sizing over exact quotes, and
   optional simulation (`SCAN_SIMULATE=1` + `SCAN_SIMULATION_PAYER`).

Both surfaces share one quoting surface (`DexAdapter::quote_exact_in`), one
sizing core (`arb-strategy::graph`), one cost model (`arb-strategy::costs` +
`ExternalCosts`), and one transaction composer (`arb-tx`).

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
  → risk gate (arb-strategy::risk) on each ready loop
  → plan (loan amount from sizing; costs from ExternalCosts)
  → compose (arb-tx, Transaction V1 seal)
  → simulate (executor; measured-CU two-pass when configured)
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
  → Bellman sizing over the full candidate cycle
    (memoized V(m,a), depth-boundary-aware candidates, budgeted)
  → dynamic-tip ↔ sizing fixed-point convergence (≤ 2 iterations)
  → status classification (never reports "optimal" unless the candidate set
    was fully evaluated and costs complete)
  → optional simulation (SCAN_SIMULATE) → JSON report + monitored account keys
```

## Transaction shape (arb-tx, Transaction V1)

```
[ComputeBudget: limit (measured or configured), price]
[ix 0] Kamino flash borrow (reserve, receiver ATA, amount)
[ix 1] swap leg A (adapter-composed, full account metas)
[ix 2] swap leg B
[ix 3] Kamino flash repay (principal + origination fee, exact)
[Jito bundle mode: tip transfer + jitodontfront guard]
```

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
