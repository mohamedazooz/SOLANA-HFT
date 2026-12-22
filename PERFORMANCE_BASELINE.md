# Performance Baseline

Measured in this session where the sandbox allows; inherited measurements are
labeled with their source. No unverified numbers.

## Toolchain-level baseline (this session, sandbox)

| Metric | Value | Command |
|--------|-------|---------|
| Workspace check (cold, all targets) | ~8 min incl. dependency compilation | `cargo check --workspace --all-targets` |
| Workspace check (warm, incremental) | 1m 06s | same |
| Clippy (warm, all targets) | 2m 16s | `cargo clippy --workspace --all-targets -- -D warnings` |
| Full test suite (warm) | 622 tests | `cargo test --workspace` |
| Compile warnings | **0** | check + clippy clean |

Note: release-profile builds in this sandbox require the same `OPENSSL_DIR`
workaround as checks (see ENGINEERING_BASELINE.md); no release benchmark was
run here because the hot-path numbers below require production-like market
data feeds that the sandbox cannot generate.

## Inherited measured baselines (from repo evidence, prior sessions)

| Metric | Value | Source |
|--------|-------|--------|
| Devnet end-to-end realized PnL | +2,958,935 lamports, finalized tx `7Xj8vPGn…CyuNA` (fee 705,000 lamports) | `docs/reports/DEVNET-EXECUTION-REPORT-2026-12-06.md` |
| Scanner WS re-evaluation latency percentiles | exported p50/p95/p99 in every scan report (`ws_reevaluation_latency_p{50,95,99}_us`) | `apps/bot/src/scanner/scan_multi/run.rs` |
| Bellman sizing elapsed | exported per evaluation (`optimizer_elapsed_ns`, `states_visited`, `quotes_attempted`, `memoized_hits`) | `arb-strategy::graph::BellmanSizingReport` |
| Candidate budgets | Bellman API defaults 128 candidate inputs / 128 states per input; current `scan_multi` exact loan-size budget is `SCAN_MAX_LOAN_SIZE_EVALUATIONS` (default 1,024, accepted 64..=2,048) | `arb-strategy::graph` and `apps/bot/src/scanner/scan_multi/evaluation.rs` |

The hot path exports its own latency evidence on every run rather than relying
on a static document: latency histograms are computed from ring-buffer samples
(`latency_percentile_us`) inside the scanner loop, and the engine records
`discovery_latency` + `incoherent_refreshes_total` metrics.

## Incremental-processing design points (verified in code)

- Dirty-key → dirty-loop index: unchanged loops are skipped entirely; Clock
  heartbeats never mark loops dirty (`cycle.rs`).
- Batch hydration: all pending discovery keys fetched in one HTTP batch per
  cycle instead of per-loop fetches (`cycle.rs`).
- `pool_bundle_cache` keyed by discovery fingerprint: repeated discovery is
  avoided while the loop's dependency set is unchanged.
- Priority-fee samples cached with TTL + negative caching (1,024-entry cap)
  (`pricing.rs`).
- Coherent-snapshot fast path: when the final dependency closure is unchanged,
  the first coherent snapshot is reused without refetch (`evaluation.rs`).
- Bellman memoization: identical (mint, amount) states across candidate sizes
  reuse exact quotes (`memoized_hits` counter).

## What is NOT yet measured (honest gaps)

- p99 end-to-end under production-grade WebSocket load (multi-hundred pool
  universe with real churn). Reproducing it requires a live feed; the wiring
  is test-verified, the number is not.
- Release-profile CPU/alloc profiles (`pprof`) were not re-run in this
  sandbox; prior runs are referenced in `docs/20-phase-e-performance-engineering.md`.

## Hot-path microbenchmark, 2026-12 run (`bench_pipeline`)

Command: `cargo run --release --locked -p bot --example bench_pipeline`
(200 iterations per stage, in-sandbox release build; absolute values are
sandbox-noisy — treat ratios and regressions, not absolute µs, as the signal).

| Stage | p50 of 4 runs |
|---|---|
| DLMM exact-in quote (single pool) | 51–54 µs |
| Route graph cycle discovery (4 pools → 6 routes) | 1 µs |
| 3-hop chained exact evaluation (one size) | 582–600 µs |
| Loan sizing optimizer, 32 candidates | 8.6–8.8 ms (~270 µs/candidate) |
| V1 compose → seal → sign → wire-roundtrip | 161–165 µs |

Takeaways:

- Cycle discovery over the indexed graph is effectively free (1 µs); the
  optimizer dominates at ~270 µs/candidate because each candidate re-quotes the
  full 3-hop chain. Bellman API budgets are function-level inputs, not active
  `SCAN_BELLMAN_*` environment controls. The current `scan_multi` environment
  budget is `SCAN_MAX_LOAN_SIZE_EVALUATIONS`; raising it multiplies quote work
  per selected route and must be measured against latency and CPU headroom.
- Transaction planning (compose/seal/sign, ~165 µs) is ~3.5x cheaper than a
  single chained evaluation — re-planning without a material state change would
  be waste, matching the single-plan-per-cycle design.

Benchmark fixture repairs (the example had drifted behind adapter validation):

- `apps/bot/examples/bench_pipeline.rs` reserve token accounts: authority is now
  the pool (was the reserve PDA itself) and the SPL account state byte is set to
  `Initialized`, matching the adapter's fail-closed decode; kLend vault
  snapshots (liquidity supply + fee vault, authority = lending-market authority
  PDA) added so `evaluate_multi_hop_route`/`optimize_loan_amount` resolve.

Still-open measurement gaps are unchanged from the section above: production
WS-load p99 and pprof profiles require a live feed/host.
