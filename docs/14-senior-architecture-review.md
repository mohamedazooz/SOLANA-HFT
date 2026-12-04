# Senior Architecture Review: Parallel HFT Pipeline

**Date:** 2026-12-04  
**Repository:** `mohamedazooz/SOLANA-HFT`  
**Scope:** Rust execution path, WebSocket ingestion, state snapshots, risk admission, transaction preparation, dispatch, and CI gates.

## Executive verdict

The repository has a useful safety foundation, but the trading hot path is **not yet a parallel pipeline**. The current implementation overlaps a small number of independent bootstrap RPC reads and has bounded WebSocket queues, while route execution remains sequential and `Engine::run_once` still owns most of the lifecycle.

Do not parallelize whole `run_once` calls or submit candidates directly from worker tasks. First separate pure evaluation from side effects, make risk/capital admission atomic, and schedule by the final transaction's writable-account set.

## Evidence inspected

- `apps/bot/src/main.rs`: `Bot::run_cycle`, `process_account_updates`, and the configured loop iteration.
- `crates/arb-executor/src/engine.rs`: `Engine::build_view`, `discover_keys`, and `Engine::run_once`.
- `crates/arb-executor/src/lib.rs`: `Executor::execute`.
- `crates/arb-strategy/src/risk.rs`: `RiskLedger::check`, `record_trade`, and `RiskGate::admit_with_ledger`.
- `crates/arb-state/src/lib.rs`: `AccountStore::apply`, `bundle`, `replace_all`, and uncertainty handling.
- `crates/arb-executor/src/metrics.rs`: current Prometheus counters/gauges.
- `.github/workflows/rust.yml` and `.github/workflows/devnet-smoke.yml`.

## Current architecture and constraints

### Ingestion and state

The WebSocket feed has bounded queues and a fail-closed state recovery model. The bot applies account updates on its coordinator path and coalesces an account batch into at most one engine cycle. This is a sound boundary to preserve.

PR #22 adds bounded-channel foundations. Its review identified that failure notifications must not be dropped when the bounded failure queue is full; the fix is in commit `f61a2db` on that PR branch and must pass the updated CI run before merge.

### Discovery and evaluation

`Bot::run_cycle` iterates configured loops sequentially. For each loop it discovers/fetches missing accounts, subscribes to them, derives user accounts, and calls `Engine::run_once` before proceeding to the next loop.

`Engine` currently owns one `Arc<dyn DexAdapter>` and one `Arc<dyn FlashLoanSource>`. `ArbLoop` models exactly two pools. Consequently, the execution engine currently represents a two-pool route using one DEX adapter; scanner breadth must not be mistaken for multi-DEX or three-pool execution support.

`Engine::build_view` performs bounded iterative account discovery/fetch convergence. `Engine::run_once` then performs marginal filtering, fee resolution, quote sizing/optimization, dynamic tip repricing, risk admission, instruction composition, v1 sealing, simulation, and dispatch.

### Risk and dispatch

`RiskLedger::check` reads daily-loss and trade-rate state through separate lock acquisitions. `run_once` calls admission before dispatch, while trade-rate recording happens after a submitted outcome. This is safe enough for a single coordinator, but it is not an atomic reservation protocol for concurrent candidates.

`Executor::execute` checks blockhash margin and risk again, simulates, then either returns simulate-only or signs/journals/dispatches through RPC or Jito. This combines validation, simulation, and irreversible side effects in one call.

There is no conflict-aware transaction scheduler or in-flight wallet-capital reservation layer. A shared fee payer is itself a writable account, so a single-wallet deployment may serialize otherwise independent routes. The scheduler must inspect final compiled transaction account metadata, including lookup-table-loaded addresses, rather than only pool IDs.

### Metrics and baseline gap

Current metrics are mostly counters and last-value gauges. `CycleReport` has optimizer elapsed time, but the system does not yet expose a consistent set of per-stage latency distributions, event lag, queue pressure, snapshot age/generation, worker saturation, or dispatch-to-land timing. Without these, speedup claims cannot be validated.

`Bot::run_cycle` uses `std::thread::scope` to spawn two threads for independent clock/account and blockhash reads. This is acceptable as a limited bootstrap optimization, but creating OS threads on every hot cycle should be replaced only after measurements justify a persistent bounded worker/runtime design.

## Findings and priorities

| Priority | Finding | Required action | Gate |
|---|---|---|---|
| P0 | No trustworthy stage latency baseline | Add fixed-bucket histograms and queue/event/snapshot metrics; record p50/p95/p99 from exported histograms | Repeatable baseline report under replay/load |
| P0 | Failure signal could be lost on a full bounded channel | Await delivery or use a lossless supervisor signal; fail closed on overflow | CI regression test + disconnect/overflow test |
| P1 | `run_once` mixes evaluation, preparation, simulation, dispatch | Extract owned stage contracts and preserve `run_once` as a compatibility wrapper | Existing behavior and tests unchanged |
| P1 | One DEX adapter and two-pool route model | Define explicit route/leg adapter binding and validate route graph before execution | Two-pool cross-DEX route fixture; reject unsupported 3-pool route |
| P1 | Risk check and trade recording are not an atomic reservation | Add admission reservations with commit/release semantics; include in-flight notional and daily limits | Concurrent admission race test |
| P1 | No final-account conflict scheduler | Derive read/write sets from sealed transaction message; serialize intersections on writable keys | Deterministic conflict matrix tests |
| P1 | No wallet capital reservation | Reserve fee payer SOL, token inventory, flash liquidity and worst-case fees before preparation/dispatch | Parallel candidate overcommit test |
| P2 | Sequential route evaluation | Bounded fixed worker pool over immutable versioned snapshots; deterministic result aggregation | Burst/replay throughput and tail-latency comparison |
| P2 | Per-cycle OS thread creation | Reuse a bounded worker pool or runtime tasks for blocking RPC boundaries | Benchmark against serial baseline |
| P2 | Metrics omit stage distributions | Add histograms for ingest lag, snapshot, discovery, quote/sizing, risk, prepare, simulation, dispatch, landing | Prometheus histogram validation |
| P3 | End-to-end proof is incomplete | Devnet account updates, SDK quote parity, simulation, submission tracking and finalized reconciliation | Evidence bundle with signatures/slots/realized PnL |

## Target pipeline

```text
WebSocket subscriptions
  -> normalize / sequence / deduplicate
  -> bounded event fabric + overflow supervisor
  -> canonical AccountStore + generation counter
  -> dirty-route index (coalesce affected routes)
  -> immutable coherent snapshot per generation
  -> bounded discovery workers
  -> bounded pure quote / sizing / economics workers
  -> deterministic candidate aggregation and ranking
  -> central atomic risk + capital admission
  -> bounded transaction preparation workers
  -> extract final read/write account sets
  -> conflict-aware dispatch scheduler
  -> bounded simulation / Jito or RPC dispatch
  -> signature / bundle landing tracker
  -> finalized reconciliation and realized PnL
  -> feedback to risk, landing model and route priorities
```

### Concurrency rules

1. Workers may read immutable snapshots only. They must never mutate the canonical account store or risk ledger.
2. Each candidate carries route ID, snapshot generation, account digests, observed slot, expiry/blockhash context, and a deterministic candidate ID.
3. Any candidate whose generation is stale, whose required account digest changed, or whose blockhash margin is insufficient is rejected before dispatch.
4. Stateful risk and capital admission is centralized and atomic. A reservation is committed on accepted submission and released on a definitive pre-submit failure; uncertain submission outcomes remain reserved until reconciled.
5. Two prepared transactions may dispatch concurrently only when their final writable-account sets do not intersect and wallet/capital reservations both succeed. Read-only overlap is allowed.
6. Same fee payer, wallet token accounts, flash-loan reserve/vaults, writable pool/vault accounts, and Jito tip account are part of the conflict set when writable in the final message.
7. All queues and worker counts are bounded. Overflow of state-bearing events triggers uncertainty and recovery; it must never silently discard state.
8. Aggregation order is deterministic (stable route/candidate key), independent of worker completion order.
9. Simulation concurrency is bounded separately from quote concurrency to avoid RPC saturation.
10. Live dispatch remains behind kill switch, risk reservation, fresh blockhash, simulation policy, durable submission intent, and reconciliation.

## Delivery plan

### P0 — CI and measurable baseline

- Keep Rust CI strict: format, locked workspace check, all tests, Clippy with `-D warnings`.
- Keep Devnet smoke separate from deterministic unit tests; no real trade submission in PR CI.
- Add per-stage histograms and queue/snapshot metrics before changing concurrency.
- Capture serial baseline on deterministic replay and bounded burst fixtures.

### P1 — Stage contracts

- Split `Engine::run_once` into `evaluate_candidate`, `prepare_transaction`, and `dispatch_prepared`.
- Preserve `run_once` as a serial wrapper so existing callers and behavior remain stable.
- Move mutable risk admission out of worker evaluation and into a central reservation coordinator.
- Keep account-store mutation on the single coordinator path.

### P2 — Bounded parallel evaluation

- Introduce route IDs, immutable snapshot generations and a dirty-route coalescing index.
- Use a fixed bounded worker pool; do not spawn one task per opportunity.
- Parallelize discovery and pure quote/sizing only after adapters are proven `Send + Sync` and deterministic for a fixed snapshot.
- Aggregate and rank deterministically; discard stale generations.

### P3 — Safe preparation and dispatch

- Prepare candidate transactions independently after central admission.
- Extract the final compiled message's writable/read-only account sets, including lookup-table addresses.
- Add wallet/capital reservations and conflict-aware dispatch scheduling.
- Serialize conflicts; allow parallel dispatch only for disjoint writable sets and successful independent reservations.

### P4 — Proof and rollout

- Deterministic replay, burst, queue overflow, duplicate update, disconnect/reconnect, stale snapshot, fork, blockhash expiry, simulation failure, submit timeout and duplicate-submit tests.
- Devnet: prove account updates, quote parity, flash-loan + swap + swap simulation, submission tracking, landing status and finalized reconciliation.
- Compare p50/p95/p99 and throughput against the P0 serial baseline. Do not enable live parallel dispatch until safety gates pass.

## CI/CD observations

- Rust CI uses `cargo fmt --all -- --check`, `cargo check --workspace --locked`, `cargo test --workspace --locked`, and `cargo clippy --workspace --all-targets --locked -- -D warnings`.
- The Devnet smoke workflow compiles the scanner and parity harness, stress-tests WebSocket dirty-route coalescing, compares Raydium SDK V2 quotes to Rust, and verifies live Devnet account/Clock notifications. Its diagnostic full inventory step is explicitly non-blocking; it is not proof of executable arbitrage or landed trades.
- On 2026-12-04, PR #22's Rust CI first failed on a strict Clippy `useless_conversion` in `apps/bot/examples/raydium_sdk_parity.rs`; fixed in `3f4af7f`, after which Rust CI passed. A subsequent review found the bounded failure-channel drop path; fix committed as `f61a2db`, with updated CI running at review time.

## External engineering references

- Tokio bounded MPSC and backpressure: https://docs.rs/tokio/latest/tokio/sync/mpsc/
- Tokio channels and bounded queues: https://tokio.rs/tokio/tutorial/channels
- Solana accountSubscribe notification context and account data: https://solana.com/developers/docs/rpc/websocket/accountsubscribe
- Solana instruction account metadata and parallelism: https://solana.com/developers/docs/core/instructions/instruction-structure
- Solana runtime read/write account concurrency: https://beta.docs.solanalabs.com/validator/runtime
- Solana transaction processing pipeline: https://solana.com/developers/docs/core/transactions/transaction-pipeline

## Non-claims

This review does not claim that the complete parallel pipeline is implemented, that 3-pool or cross-DEX execution is supported by `Engine`, or that Devnet/live arbitrage has landed. Those claims require the acceptance evidence listed above.
