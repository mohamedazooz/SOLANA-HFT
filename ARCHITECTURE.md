# SOLANA-HFT Architecture (On-chain / Off-chain / Hot Path)

Repository: `mohamedazooz/SOLANA-HFT`. This document maps **implemented** code paths only.

## On-chain boundary

Programs and account layouts are consumed via protocol adapters; this repo does not deploy custom arbitrage programs.

| Protocol | Crate | Program IDs (config) |
|----------|-------|----------------------|
| Meteora DLMM | `crates/arb-meteora-dlmm` | `MeteoraConfig.program_id` |
| Raydium CPMM/CLMM | `crates/arb-raydium` | `RaydiumConfig` |
| Meteora DAMM v2 | `crates/arb-damm-v2` | router in `apps/bot/src/router.rs` |
| Kamino kLend flash loan | `crates/arb-kamino-klend` | `KaminoConfig` |
| Token / Token-2022 | adapters via `arb-protocol-interface` | SPL program IDs |

Transaction construction (compute budget, v1 size 4096, ALTs, min_out enforcement) lives in `crates/arb-tx`.

```mermaid
flowchart TB
  subgraph chain [OnChain]
    DLMM[Meteora DLMM]
    RAY[Raydium pools]
    KAM[Kamino reserve]
    SPL[SPL Token]
  end
  subgraph tx [TxBuild arb-tx]
    FL[Flash borrow/repay]
    SW1[Swap leg A]
    SW2[Swap leg B]
    CU[Compute budget]
  end
  DLMM --> SW1
  RAY --> SW2
  KAM --> FL
  SPL --> FL
  FL --> SW1 --> SW2 --> FL
  CU --> tx
```

## Off-chain boundary

| Concern | Module |
|---------|--------|
| Startup / config | `apps/bot/src/main.rs`, `bootstrap.rs`, `crates/arb-config` |
| HTTP RPC bootstrap | `apps/bot/src/rpc.rs`, `crates/arb-provider` |
| WebSocket ingest | `crates/arb-ingestion/src/data_feed.rs` |
| Feed continuity | `apps/bot/src/feed.rs` (`FeedState`, HTTP rebuild) |
| Lifecycle / reconnect | `apps/bot/src/lifecycle.rs` |
| Discovery (offline) | `apps/bot/src/scanner/scan_multi/*`, `universe.rs` |
| Pool inventory | `DISCOVERY_MODE=auto`, `DISCOVERY_INVENTORY_FILE` |
| Metrics / audit | `crates/arb-executor/src/metrics.rs`, `apps/bot/src/audit.rs` |
| Telegram (async send) | `apps/bot/src/telegram.rs` |
| Reconciliation | `apps/bot/src/transaction_reconciliation.rs` |

```mermaid
flowchart LR
  RPC[HTTP RPC]
  WS[WebSocket]
  INV[Inventory / scan_multi]
  RPC --> Boot[Bootstrap snapshot]
  WS --> Feed[feed.rs]
  INV --> Loops[strategy.loops]
  Boot --> Store[arb-state AccountStore]
  Feed --> Store
  Loops --> Cycle[cycle.rs]
```

## Hot path (latency-critical)

```text
WS batch → pipeline → normalizer → AccountStore::apply
  → Bot::run_cycle → Engine::evaluate_loop_opportunity (quote/profit/risk)
  → Engine::run_once execute path (compose → simulate → submit if enabled)
```

| Stage | Code |
|-------|------|
| Receive / backpressure | `data_feed.rs` try_send; `feed.rs` rebuild on overflow |
| State update | `arb-state::AccountStore::apply`, fork guard |
| Snapshot view | `Engine::build_view`, `SnapshotView::coherent` |
| Marginal filter | `arb-strategy::marginal_spread_filter` |
| Exact quote + sizing | `optimizer::optimize_loan_amount_scored`, `evaluate_loop` |
| Profit breakdown | `arb-types::ProfitBreakdown`, `loop_eval.rs` |
| Risk gate | `arb-strategy::risk::RiskGate` (restored full checks) |
| Execution | `arb-executor::Executor::execute` (simulation-first) |

```mermaid
sequenceDiagram
  participant WS
  participant Feed
  participant Store
  participant Eval as evaluate_loop_opportunity
  participant Exec as run_once execute
  WS->>Feed: account updates
  Feed->>Store: apply
  Feed->>Eval: cycle tick
  Eval-->>Feed: stage + optional PreparedLoop
  Feed->>Exec: if execution eligible
  Exec-->>Feed: SimulatedOnly or Submitted
```

## Discovery vs execution separation

- `Engine::evaluate_loop_opportunity` performs state build, marginal filter, exact pricing, profit calculation, and risk admission **without** requiring Jito tip accounts for discovery-only outcomes.
- Missing tip configuration increments `execution_unavailable` funnel counter; profitable uneconomic routes return explicit `ProfitBreakdown.rejection_reason`.
- Live submission remains gated by `ExecutionPolicy`, signer backend, and kill switch at `Executor::execute`.