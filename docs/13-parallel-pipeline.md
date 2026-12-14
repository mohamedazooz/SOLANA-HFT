# SOLANA-HFT: Event-Driven Parallel Pipeline

Status: target architecture plus first implementation slice.
Branch: feat/parallel-event-driven-pipeline-2026-12-04.

## Decision

Refactor the bot into an event-driven, bounded, parallel pipeline. Parallelize independent ingestion, discovery, quote, sizing, and transaction-preparation work. Keep canonical state mutation ordered, final risk/capital admission centralized, and dispatch conflict-aware.

## Target flow

WebSocket subscriptions -> normalize/sequence/deduplicate -> bounded account queue -> canonical AccountStore -> immutable versioned snapshots -> parallel DEX discovery -> parallel quote workers -> parallel route composition and sizing -> exact economics/EV ranking -> central risk and capital admission -> parallel side-effect-free transaction preparation -> account-lock and wallet-reservation scheduler -> Jito/RPC dispatcher -> signature/bundle landing tracker -> finalized reconciliation and realized PnL -> state feedback.

## Stage contracts

| Stage | Concurrency | Contract |
|---|---|---|
| WebSocket ingestion | Concurrent account subscriptions | WebSocket-only market data; HTTP remains bootstrap/recovery, blockhash, simulation and reconciliation |
| Normalize/deduplicate | Bounded and key-aware | Suppress exact duplicates; never silently drop unique updates |
| State apply | Single logical writer / ordered batches | Preserve slot/version monotonicity, fork detection and coherent snapshots |
| Discovery | Bounded fan-out per DEX/program | Newly discovered accounts fetched and subscribed before route is quoteable |
| Quotes | Bounded CPU worker pool | Pure computation on immutable versioned snapshots; no I/O while holding state locks |
| Sizing/economics | Parallel independent routes | Raw integer arithmetic; all costs counted once; net profit is source of truth; EV only ranks |
| Risk admission | Centralized | Enforce wallet capital, notional, daily loss, rate, min-profit, slippage, CU, message size and kill switch |
| Transaction preparation | Parallel and side-effect-free | Build/seal/sign candidates; no dispatch side effects |
| Dispatch | Parallel only for non-conflicting candidates | Reserve wallet funds; derive read/write account sets; serialize conflicting writable locks |
| Landing/reconciliation | Concurrent but rate-limited | Bundle receipt is not landing; reconcile signatures and realized PnL exactly once |

## Safety invariants

1. No gRPC ingestion.
2. All queues and worker pools are bounded. Saturation is observable; no silent loss of unique account updates.
3. Any feed gap, overflow, fork, stale/missing account or failed recovery pauses quoting until a complete snapshot is restored.
4. Every candidate carries snapshot provenance and is revalidated for freshness and blockhash validity before dispatch.
5. Economic and risk gates remain authoritative; parallelism cannot bypass them.
6. Persist pre-dispatch intent and use idempotency keys to prevent duplicate sends or double-booked PnL.
7. Jito bundles are sequential and atomic, max five transactions; intersecting read/write locks compete in the same auction. A returned bundle ID is not proof of landing.
8. No global async mutex is held across network I/O.

## Rollout

### P0 — Baseline
Map WS-to-PnL data flow; measure p50/p95/p99 stage latency, queue depth, event lag, candidate count, CPU, RPC/simulation calls, dispatch and landing. Establish deterministic replay fixtures.

### P1 — Bounded event fabric
Bound command/failure/event queues, typed event envelopes, explicit overflow/recovery, supervisor lifecycle and cancellation. AccountStore remains canonical.

### P2 — Parallel discovery and evaluation
Separate discovery/fetch/subscribe from quote calculation. Batch new accounts. Extract pure quote/sizing/economics from side-effecting execution. Evaluate immutable snapshots with bounded workers and deterministic ranking.

### P3 — Prepared transactions and scheduler
Split Engine::run_once into evaluate_candidate, prepare_transaction and dispatch. Prepare candidates concurrently. Add wallet/capital reservations and final freshness checks. Schedule non-conflicting account lock sets concurrently; serialize conflicts.

### P4 — Proof and rollout
Per-stage histograms and queue metrics; deterministic replay, burst/load, disconnect/reconnect, overflow, blockhash expiry and duplicate-submit tests. Devnet proof requires live WS account updates, flash-loan + multi-swap simulation, submission correlation and finalized reconciliation. Shadow -> Devnet -> capped live only with operator approval.

## Current code findings (2026-12-04)

- data_feed.rs already has WebSocket PubSub, ordered account batches, endpoint failover and a bounded event queue.
- It had unbounded Tokio command and failure channels; this branch bounds them.
- Bot::run_cycle fetched clock/account state and blockhash sequentially; this branch overlaps those independent reads while applying state changes on the coordinator thread.
- Configured loops are still sequential.
- Engine::run_once currently combines snapshot build, quote/sizing, risk admission, transaction composition/sealing, simulation and dispatch. It must be decomposed before safe loop-level parallel dispatch.
- Scanner has limited parallel fetch work; candidate construction and parts of scanning remain sequential.

## Acceptance gates

- No unbounded live event/control queues.
- No unique update silently dropped; overload causes controlled pause/recovery.
- State uncertainty always disables quote and dispatch.
- Serial and parallel replay produce identical candidate ordering, raw amounts, costs and risk decisions.
- No simultaneous submissions share reserved wallet funds or conflicting writable account locks.
- Queue depth stays bounded under bursts.
- Benchmark p50/p95/p99 against P0 baseline.
- Devnet evidence required; unit tests alone do not prove landing or production readiness.

## References

- Solana WebSocket: https://solana.com/docs/rpc/websocket
- Tokio channels and backpressure: https://tokio.rs/tokio/tutorial/channels
- Tokio bounded mpsc: https://docs.rs/tokio/latest/tokio/sync/mpsc/fn.channel.html
- Jito transaction send, bundles, auction and lock patterns: https://docs.jito.wtf/lowlatencytxnsend/
- Agave runtime and account read/write locking: https://docs.anza.xyz/validator/runtime
