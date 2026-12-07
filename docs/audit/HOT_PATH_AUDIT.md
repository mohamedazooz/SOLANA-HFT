# Hot Path Audit

## Critical path (implemented)

`data_feed.rs` (WS) → `lifecycle.rs` (batch) → `feed.rs::process_account_updates` → `AccountStore::apply` → `cycle.rs::run_cycle` → `Engine::evaluate_loop_opportunity` → optional `run_once` execute.

## Non-blocking off-path

- Telegram: `maybe_flush` spawns a thread for `sendMessage` (`telegram.rs`).
- Audit JSONL: bounded channel, drop on full (`audit.rs`).
- Reconciliation: periodic in `cycle.rs` (still on cycle thread — known P1 bottleneck).

## Instrumentation (this branch)

Prometheus histograms added/registered in `crates/arb-executor/src/metrics.rs`:

| Metric | Observed in |
|--------|-------------|
| `hft_ws_receive_duration_seconds` | `feed.rs` (receive lag vs `received_at_ns`) |
| `hft_state_update_duration_seconds` | `feed.rs` (`store.apply`) |
| `hft_ingest_normalize_duration_seconds` | existing batch normalize |
| `hft_discovery_duration_seconds` | existing per-loop discovery |
| `hft_quote_duration_seconds` | reserved / alias `quote_size_latency` in cycle |
| `hft_profit_calculation_duration_seconds` | reserved for evaluator timing |
| `hft_risk_check_duration_seconds` | reserved |
| `hft_compose_simulate_duration_seconds` | existing |
| `hft_sign_send_duration_seconds` | existing |

Counters: `hft_backpressure_rebuilds_total`, `hft_state_uncertain_total`, engine `DiscoveryFunnel` snapshot fields logged from `cycle.rs`.

## Measured evidence

From `cargo test -p arb-executor metrics::tests::latency_histogram_exports_*` (unit test):

- Histogram exports cumulative buckets with count/sum (3 samples, sum ≈ 7.025ms synthetic).

Runtime p50/p99 requires shadow run with `METRICS_BIND`; not fabricated in this report.

## Blocking operations removed or isolated

| Issue | Mitigation |
|-------|------------|
| WS queue wedge | `FeedState` + `try_recover_degraded` HTTP rebuild |
| Tip accounts required for quote | Moved to post-risk execution eligibility |
| Telegram HTTP on cycle thread | Background thread send |