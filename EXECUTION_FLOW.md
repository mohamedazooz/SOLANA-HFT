# EXECUTION_FLOW

## Lifecycle (actual call path)
```
WebSocket (arb-ingestion::data_feed) / HTTP (arb-provider)
  → AccountStore::apply            (arb-state/src/lib.rs:141)   fork/monotonic guard
  → Bot::run_cycle                 (apps/bot/src/cycle.rs:30)
      fetch_clock_and_accounts + latest_blockhash/block_height  (concurrent, cycle.rs:47)
  → AccountStore::bundle           (arb-state/src/lib.rs:209)   missing/stale/skew guard
  → Engine::run_once               (arb-executor/src/engine.rs)
      discover_keys → fetch → build_view (MAX_DISCOVERY_ROUNDS=8 fixpoint)
  → depth_sizing_hint + optimize_loan_amount_scored (arb-strategy/src/optimizer.rs)
  → evaluate_loop (exact integer quote per candidate, both legs)
  → RiskGate (arb-strategy/src/risk.rs) + oracle validate (costs.rs)
  → compose_flash_arb / compose_multi_hop_flash_arb (arb-tx)
  → seal_message_v1 (compute/priority-fee config, size/account caps)
  → simulate (PooledRpcTransport::simulate_v1_wire)
  → sign (SealedV1::sign) → submit (RPC or Jito bundle)
  → confirm → reconcile (transaction_reconciliation.rs, double-entry ledger)
  → Metrics / Telegram
```

## Stage ownership
| Stage | Entry | Exit | Owner |
|-------|-------|------|-------|
| Ingestion | `data_feed::run` | `AccountUpdate` | arb-ingestion (only stream owner) |
| State | `AccountStore::apply` | `bundle()` view | arb-state (canonical snapshots) |
| Discovery | `discover_keys` | `DiscoveredKeys` | adapters |
| Sizing | `optimize_loan_amount_scored` | `SizingReport` | arb-strategy |
| Quote | `evaluate_loop` | `ArbPlan` | arb-strategy + adapters |
| Risk | `RiskGate::check` | approval | arb-strategy |
| Compose/Seal | `compose_*` / `seal_message_v1` | `SealedV1` | arb-tx |
| Execute | `Executor` | `ExecutionOutcome` | arb-executor |
| Reconcile | `reconcile_once` | ledger | apps/bot |

## Failure / silent-drop points (classified)
| Location | Class | Note |
|----------|-------|------|
| `feed.rs:157-169` backpressure early-return | TRADEOFF (C1–C3) | rebuild path exists; chronic backpressure degrades feed |
| `cycle.rs:157-188,256-267` loop `continue` on bundle/discovery error | REQUIRED safety | loop skipped this cycle, retried next |
| `state.rs:216-218` missing key ⇒ `Missing` | REQUIRED safety | never quote partial state |
| `state.rs:142-144` uncertain ⇒ `Uncertain` | REQUIRED safety | rebuild required |
| scanner `quote_rejected` JSON | OBSERVE only | candidate logged, not executed |

No silent drop bypasses the risk gate or the repayment check.

## Corrected architecture
Already layered per `docs/01-architecture.md`: foundation → data → protocol →
strategy → execution → operations. Single opportunity/execution pipeline; no
strategy bypasses shared validation/profitability. Bottlenecks (per-cycle RPC,
sequential loops, sync reconcile) are documented in BLOCKERS-AUDIT.md §5 (P1).