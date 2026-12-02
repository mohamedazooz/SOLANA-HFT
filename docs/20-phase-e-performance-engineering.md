# Phase E — Performance Engineering and Runtime Hardening

## Objective

Maximize expected realized profit per unit time while preserving exact quote
semantics, atomic V1 execution, durable pre-dispatch intent, and finalized-only
accounting. The optimization target is **net realized value per opportunity**,
not raw scanner throughput.

## Changes in this increment

### E-01 — Eliminate redundant winning-candidate quotes

`optimize_loan_amount` previously memoized only `net_profit_raw`, then called
`evaluate_loop` again for the winning amount. The final call repeated the flash
term derivation, both DEX adapter quotes, fee-ledger construction, and quote
provenance construction. The cache now retains the successful `ArbPlan` and
returns that exact evaluated plan. The winning candidate is not re-quoted.

The cache is pre-sized to the candidate budget. The candidate-budget head
calculation uses saturating multiplication to avoid a `usize` overflow for
extreme configuration values.

### E-02 — Reprice dynamic Jito cost without re-quoting pools

The optimizer chooses size with zero dynamic tip, then the engine computes a
fixed tip for the selected plan. A tip changes only transaction-level lamport
cost; it does not change either pool's reserves, swap input, output, or fee
calculation. `ArbPlan::reprice_external_costs` therefore updates the checked
loan-mint cost, net profit and external fee-ledger entries while preserving
both exact protocol quotes and their provenance.

The method rebuilds all lamport-denominated entries before adding the new
network, priority and tip costs. Repeated calls cannot duplicate tip entries.
No valuation means rejection when non-zero lamport costs exist. No float math
is introduced.

### E-03 — Optimizer timing telemetry

`SizingReport` records end-to-end optimizer wall time in nanoseconds. The
engine carries this value into `CycleReport`; all outcome logs include optimizer
latency and successful/infeasible candidate counts. This is a measurement
surface, not a claim of improved p50/p95 until it is collected on a fixed
hardware/provider workload.

## Performance invariants

- A quote candidate is evaluated at most once per loan amount per immutable
  `SnapshotView`.
- The final chosen plan must be byte-for-byte quote-equivalent to the winning
  cached evaluation; no quote is silently refreshed against a different view.
- Changing only network/priority/tip costs cannot invoke a DEX quote.
- Repricing must retain pool/flash fees and quote provenance and replace (not
  append duplicate) lamport-denominated fee entries.
- All financial arithmetic remains checked integer/fixed-point arithmetic.
- No stale or incomplete account view is accepted to improve throughput.
- Transaction V1 remains the only execution format; live broadcast remains
  gated.

## Highest-value next optimizations (not silently enabled)

1. **Move reconciliation polling off the opportunity hot path.** Use a bounded
   worker and bounded queue; persist intent before dispatch; never allow a full
   reconciliation queue to drop a pending signature. Backpressure must stop
   new dispatch rather than lose accounting.
2. **Replace whole-file JSON snapshots with append-only WAL / SQLite WAL.**
   Benchmark durable `fdatasync` latency first. Keep the invariant that the
   signature and complete minimum recovery context are durable before network
   dispatch. Use one writer and idempotent signature keys.
3. **Add account-state decode caches keyed by `(pubkey, slot, write_version,
   data_digest)`** only after measuring adapter decode cost. Cache invalidation
   must be exact; a slot-only cache key is insufficient.
4. **Add Yellowstone Geyser gRPC as an optional ingestion transport** with
   bounded channels, reconnect/resubscribe, gap detection, and full snapshot
   recovery. Keep WebSocket/RPC as fallback and never quote through a gap.
5. **Profile the optimizer and protocol adapters** using release builds,
   Criterion, `cargo flamegraph`, allocation profiling, and fixed replay data.
   Do not add Rayon or parallel quote evaluation until profiling proves CPU
   saturation and snapshot immutability is guaranteed.
6. **Tune transaction landing using measured outcomes:** fresh blockhash age,
   requested V1 compute limit, loaded-account bytes, priority-fee spend, Jito
   tip spend, leader path, send-to-finalized latency, and landing probability.
   Optimize expected net PnL after failed-transaction fees, not gross quote edge.

## Benchmark protocol

Run the same deterministic captured account snapshots and route set on the
same machine, Rust toolchain, release profile and provider region. Report:

- quote/optimizer p50, p95, p99 and max latency;
- candidate attempts, successful/infeasible candidates and DEX quote count;
- allocations and peak resident memory;
- account update to usable coherent snapshot latency;
- decision-to-sign, sign-to-send, send-to-land and send-to-finalized latency;
- landing rate, simulation failure rate, realized PnL and fees by route;
- CPU utilization, scheduler delay, disk sync latency and queue depth.

Change one dimension at a time. A speedup is accepted only if quote parity,
fee-ledger parity, route feasibility, and realized-PnL reconciliation remain
unchanged. Compare at least 10k deterministic candidate evaluations and a
24-hour shadow soak before considering removal of any live-submit guard.

## Current validation status

Static source checks and deterministic arithmetic/test-source review only.
`cargo`, `rustc`, and `rustfmt` are not available in this environment; no Rust
compile, Clippy, unit-test, Criterion benchmark, flamegraph, Mainnet soak or
landing-rate improvement is claimed. Keep `ARB_LIVE=0` and `DRY_RUN=true`.
