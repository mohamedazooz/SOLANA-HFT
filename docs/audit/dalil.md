# دليل تقني — Discovery، Hot Path، والربح (English)

> النسخة العربية الموسّعة: [`../guides/dalil-ar.md`](../guides/dalil-ar.md)

## 1. Architecture boundaries

| Boundary | Where documented |
|----------|------------------|
| On-chain (programs, swaps, flash loan) | [RUNTIME_ARCHITECTURE.md](RUNTIME_ARCHITECTURE.md) |
| Off-chain (RPC, WS, inventory, ops) | Same + [`../03-live-data-and-websocket.md`](../03-live-data-and-websocket.md) |
| Hot path (quote → profit → optional execute) | [HOT_PATH_AUDIT.md](HOT_PATH_AUDIT.md) |

## 2. Discovery pipeline

```text
LOOPS_FILE / LOOPS_JSON / DISCOVERY_MODE=auto + inventory
  → bootstrap (apps/bot/src/bootstrap.rs, universe.rs)
  → WebSocket + HTTP snapshot (feed.rs, arb-state)
  → per-loop evaluate_loop_opportunity (crates/arb-executor/src/loop_eval.rs)
  → optional run_once execute (compose → simulate → submit)
```

**Funnel fields** logged from `cycle.rs`: `ready`, `state_valid`, `marginal_pass` / `marginal_reject`, `exact_priced`, `profit_calculated`, `above_min_profit`, `risk_pass` / `risk_reject`, `execution_eligible` / `execution_unavailable`.

## 3. Snapshot policy

- Coherence: `SnapshotView::coherent(max_slot_skew)` — default `max_slot_skew = 2`, `max_staleness_slots = 4`.
- WS backpressure: `FeedState` + internal HTTP rebuild (`try_recover_degraded`); never quote on uncertain store after overflow without rebuild.
- Fork guard: shallow slot lag (≤16 slots) ignored; deep regression → `ForkDetected`.

## 4. Profit engine (integer only)

```text
gross = leg_b.amount_out - flash_total_repayment
net   = gross - lamport_costs_in_loan_units (conservative ceil)
```

- DEX fees live inside adapter `amount_out`; `FeeLedger` is diagnostic — **not** subtracted again from net.
- Sub-threshold plans: stage `ProfitCalculated` + `ProfitBreakdown.rejection_reason` (not silent discovery failure).
- Full risk admission: `RiskGate` on execution path (restored 2026-12-07).

## 5. Environment (discovery)

| Variable | Role |
|----------|------|
| `DISCOVERY_MODE=auto` | Build loops from inventory |
| `DISCOVERY_INVENTORY_FILE` | Pool/reserve inventory JSON |
| `LOOPS_FILE` / `LOOPS_JSON` | Explicit loop list |
| `METRICS_BIND` | Prometheus scrape |

## 6. Safety

- Live mainnet submit: **fail-closed by default** — `Config::default` is
  Shadow with `enable_live_submit=false` and `SignerBackend::Disabled`.
  Live requires ALL of `APP_MODE=production` (or canary) +
  `ENABLE_LIVE_SUBMIT=true` + an enabled signer +
  `I_UNDERSTAND_LIVE_TRADING=1` (`crates/arb-config/src/validate.rs`).
  Legacy flags (`DRY_RUN=false`, `LIVE`, `EXECUTE_LIVE`, `ARB_LIVE`,
  `ARB_MODE=live`) are inert and never grant live authority.
- See [KNOWN_LIMITATIONS.md](KNOWN_LIMITATIONS.md) and [`../09-security-and-operations.md`](../09-security-and-operations.md).

## 7. Tests

See [TEST_REPORT.md](TEST_REPORT.md). Primary regression: `arb-strategy/tests/composition.rs`, `arb-executor` engine tests.