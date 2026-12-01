# Observability and Performance

Trace each opportunity with correlation ID, pool IDs, account slots/provenance, active bin, traversed bins, arrays, raw inputs/outputs, fee ledger, optimizer samples, Kamino reserve/fee, final message hash, simulation units/logs, signature and realized balance deltas.

Measure provider update latency, reconnect gaps, snapshot latency, quote latency per bin, optimizer p50/p95/p99, compile/simulation latency, submission-to-landing, stale rejections and predicted-vs-realized drift.

## Prometheus surface

`strategy.metrics_bind` (or `METRICS_BIND`) exposes `/metrics` with:

| Metric | Type | Meaning |
|---|---|---|
| `hft_cycles_total` | counter | engine cycles started |
| `hft_opportunities_total` | counter | profitable plans found |
| `hft_plans_rejected_total` | counter | non-risk execution rejections |
| `hft_simulations_ok_total` / `_failed_total` | counter | simulation outcomes |
| `hft_risk_rejections_total` | counter | typed risk rejections |
| `hft_submissions_total` / `hft_bundles_total` | counter | direct RPC vs bundle dispatch |
| `hft_landed_total` / `hft_failed_total` | counter | measured landing outcomes |
| `hft_state_uncertain_total` | counter | state-uncertainty events |
| `hft_reconcile_mismatches_total` | counter | finalized divergences |
| `hft_priority_fee_lamports` | gauge | last total priority fee + tip |
| `hft_net_profit_raw` | gauge | last evaluated net profit |

Landing probability is a fee-bucketed EWMA in
`arb_executor::landing::LandingTracker`; it is a measured quantity, not the
deterministic `LandingFactors` cold-start heuristic. Reconciliation
divergences are counted by `arb_state::reconcile`.

Keep RPC, database writes, notifications and dashboard work outside the quote hot path. Use bounded channels and explicit backpressure. Never log secrets.
