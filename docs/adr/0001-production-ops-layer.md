# ADR 0001 — Production operations layer

- **Status:** Accepted for the library/bot workspace (no live-submission approval implied).
- **Date:** 2026-12-01
- **Scope:** `arb-executor`, `arb-strategy`, `arb-state`, `arb-config`, `apps/bot`.

## Context

The protocol and execution layers already enforce quote parity, atomic
flash-loan repayment, simulation-first submission, typed rejection and a
stateless risk gate. The production gates still lacked the operational loop:
a dynamic priority fee, a **measured** landing probability, daily-loss and
trade-rate limits, finalized-state reconciliation, and an observability
surface. These are cross-cutting concerns; putting them in protocol crates
would violate AGENTS.md #4/#7.

## Decision

Add small, transport-free interfaces and keep all I/O in `apps/bot`:

1. `arb_executor::priority_fee::PriorityFeeSource`
   - returns recent fees in micro-lamports per CU;
   - `estimate_priority_fee` applies a nearest-rank percentile, converts to a
     v1 **total lamports** fee (`ceil(micro * CU / 1e6)`) and caps it.
2. `arb_executor::landing::{LandingStatusSource, LandingTracker}`
   - statuses: `Landed`, `Failed`, `Pending`, `NotFound`;
   - submissions are signatures or Jito bundle ids;
   - `LandingTracker` keeps a fee-bucketed EWMA (`alpha_bps`, `min_samples`)
     so `p_land` is measured rather than assumed. The heuristic
     `LandingFactors` remains the cold-start ranking fallback.
3. `arb_strategy::risk::RiskLedger`
   - UTC-day realized PnL in lamports and a rolling 60-second trade counter;
   - `RiskGate::admit_with_ledger` composes it with the existing stateless
     checks. Zero limits disable a check; live mainnet-beta requires both to
     be positive.
4. `arb_state::reconcile`
   - compares the local store against finalized RPC snapshots;
   - compares bytes only at equal slots, reports a lag beyond
     `max_reconcile_slot_delta`, and reports missing keys in either direction.
5. `arb_executor::metrics::Metrics`
   - wait-free counters/gauges and a Prometheus text exposition. The HTTP
     endpoint lives in the binary and must be bound to an internal interface.

Transport implementations in `apps/bot`:

- `getRecentPrioritizationFees` (cached for `priority_fee_refresh_ms`);
- `getSignatureStatuses` for direct RPC submissions;
- `getBundleStatuses` on the Jito block engine for bundles;
- finalized `getMultipleAccounts` for reconciliation;
- an optional `host:port` Prometheus endpoint (`strategy.metrics_bind`).

## Configuration

| Field | Default | Meaning |
|---|---:|---|
| `strategy.priority_fee_percentile_bps` | 7_500 | p75 of recent fees |
| `strategy.priority_fee_refresh_ms` | 1_000 | fee-sample cache TTL |
| `strategy.reconcile_every_n_cycles` | 30 | 0 disables reconciliation |
| `strategy.max_reconcile_slot_delta` | 5 | local-vs-finalized lag bound |
| `strategy.landing_ewma_alpha_bps` | 2_000 | EWMA weight |
| `strategy.landing_min_samples` | 8 | cold-start threshold |
| `strategy.metrics_bind` | `None` | optional `host:port` |
| `risk.max_daily_loss_lamports` | 0 | 0 disables; required live on mainnet |
| `risk.max_trades_per_minute` | 0 | 0 disables; required live on mainnet |

Environment overrides: `MAX_DAILY_LOSS_LAMPORTS`, `MAX_TRADES_PER_MINUTE`,
`PRIORITY_FEE_PERCENTILE_BPS`, `PRIORITY_FEE_REFRESH_MS`,
`RECONCILE_EVERY_N_CYCLES`, `MAX_RECONCILE_SLOT_DELTA`, `METRICS_BIND`.

## Consequences

- Protocol crates remain pure; no HTTP/WebSocket client is added to them.
- The engine remains usable without the new sources (configured price
  fallback; stateless risk gate).
- A missing/unknown fee source propagates as a typed rejection instead of a
  silent zero (docs/07).
- Reconciliation and landing polling are not on the quote hot path: they run
  after cycles / between events and are throttled.
- The metrics endpoint is unauthenticated; bind it to loopback or a trusted
  network only.
- This ADR does **not** pass a production gate. Shadow soak, provider
  fault-injection, an independent review and human approval remain open.

## Rejected alternatives

- **Static priority fee only:** ignores congestion and overpays in calm slots.
- **Heuristic `p_land` only:** cannot distinguish a fee that lands from one
  that does not; EV ranking would be fiction.
- **Risk limits inside strategy loops:** a strategy can be bypassed; the gate
  must own admission.
- **Reconciliation in the ingestion hot path:** finalized RPC is slow and
  must not block quoting.
- **Prometheus server inside `arb-executor`:** violates the transport
  boundary and makes the library non-deterministic.
