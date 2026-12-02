# Phase E implementation report — hot-path optimization

## Implemented in this archive

- Optimizer now retains the winning `ArbPlan` in its per-size cache and no
  longer performs a duplicate final `evaluate_loop` for the selected size.
- Dynamic Jito tip repricing now updates external cost arithmetic and fee-ledger
  entries without rerunning both DEX quotes.
- Added idempotent replacement of lamport-denominated fee entries.
- Added tests for repeated dynamic-tip repricing, preservation of pool fees,
  exact integer valuation, and fail-closed behavior when valuation is missing.
- Added optimizer elapsed-nanosecond telemetry to `SizingReport`, propagated it
  to `CycleReport`, and included it with candidate counts in outcome logs.
- Added Phase E design, invariants, benchmark protocol and open-source source
  register references.

## Expected computational effect (not a measured benchmark)

For a successful optimizer run, returning the winning cached plan removes one
full final `evaluate_loop` call (one flash-term derivation and two DEX quotes).
When a positive dynamic tip is applied, repricing removes another full
`evaluate_loop` call (again, two DEX quotes). Exact savings depend on adapter
and account complexity; no percentage or latency reduction is claimed without
release-mode benchmark data.

## Remaining work before production

- Compile, rustfmt, Clippy and full workspace tests on the pinned Rust toolchain.
- Add Criterion benchmarks and deterministic replay corpus; capture p50/p95/p99.
- Isolate finalized reconciliation polling from the opportunity hot path with
  durable backpressure semantics.
- Benchmark and migrate the JSON snapshots to append-only WAL / SQLite WAL
  without weakening pre-dispatch durability.
- Implement exact account decode caching only if profiling demonstrates value.
- Add Yellowstone gRPC transport only with gap detection and full recovery.
- Complete freshness-bounded non-WSOL valuation, Token-2022 withheld-fee
  accounting, official SDK differential tests, and 24-hour shadow soak.

## Validation and safety

`cargo`, `rustc`, and `rustfmt` are unavailable in this environment. This
archive is not Rust-compile-verified. Static checks and ZIP integrity are run
separately. No Mainnet performance result or live-readiness claim is made.
`ARB_LIVE=0`; `DRY_RUN=true`.
