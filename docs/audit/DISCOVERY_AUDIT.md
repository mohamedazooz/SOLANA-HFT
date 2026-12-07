# Discovery Audit — Hardcoded Conditions and Hidden Blockers

Audit branch: `feat/deep-audit-discovery-hardening` (PR #50). Method: source trace + archived [`../archive/BLOCKERS-AUDIT.md`](../archive/BLOCKERS-AUDIT.md) cross-check.

## Summary

| Severity | Fixed this branch | Intentionally preserved | Documented only |
|----------|-------------------|-------------------------|-------------------|
| P0 | 4 | 6 | 2 |
| P1 | 3 | 8 | — |

## Hardcoded Conditions and Hidden Opportunity Blockers

| Finding ID | Severity | File | Function | Classification | Status |
|------------|----------|------|----------|----------------|--------|
| D-AUD-01 | P0 | `crates/arb-strategy/src/risk.rs` | `RiskGate::admit_*` | Risk / **accidental stub on main** | **Fixed** — restored full gate from `f664564` |
| D-AUD-02 | P0 | `crates/arb-executor/src/engine.rs` | `run_once` | Execution coupling | **Fixed** — `evaluate_loop_opportunity` + tip check only at execution |
| D-AUD-03 | P0 | `apps/bot/src/bootstrap.rs` | loop load | Discovery | **Already on main** — `DISCOVERY_MODE`, `universe.rs` |
| D-AUD-04 | P0 | `apps/bot/src/feed.rs` | `try_recover_degraded` | Continuity | **Already on main** — internal HTTP rebuild vs wedged `has_current_snapshot` |
| D-AUD-05 | P1 | `crates/arb-config` defaults | `RiskConfig::default` | Discovery filter | **Preserved** — `max_slot_skew: 2`, `max_staleness_slots: 4` (documented in `dalil.md`) |
| D-AUD-06 | P1 | `engine.rs` | `marginal_spread_filter` | Discovery filter | **Preserved** — definitive reject when marginal spread fails |
| D-AUD-07 | P1 | `risk.rs` | `min_net_profit_raw` | Profitability | **Preserved** — economic floor; reports via `ProfitBreakdown` not silent `None` |
| D-AUD-08 | P1 | `arb-state` | `RPC_SLOT_LAG_TOLERANCE=16` | Data quality | **Preserved** — shallow slot rewind ignored; deep rewind → fork |
| D-AUD-09 | P2 | empty `strategy.loops` | config | Discovery | **Mitigated** — env `LOOPS_*` / `DISCOVERY_MODE=auto` error message at startup |
| D-AUD-10 | P2 | `SCAN_*` env in `scan_multi` only | Discovery | **By design** — offline scanner; bot uses inventory-driven loops |

## Discovery / execution coupling (before → after)

| Outcome | Before | After |
|---------|--------|-------|
| Unprofitable exact quote | `Ok(None)` | `LoopEvaluationOutcome` stage `ProfitCalculated` + rejection reason in logs/funnel |
| Profitable, risk fail | `Err(Risk)` | Funnel `risk_reject` + structured breakdown; `Ok(None)` from `run_once` |
| Profitable, no Jito tips | `Err(TransactionConstraints)` | Funnel `execution_unavailable`; discovery metrics still increment |
| Kill switch | Could block evaluation message | Discovery continues; `Executor::execute` rejects with kill switch |

## Regression tests added/updated

- `arb-types::opportunity::tests::breakdown_preserves_integer_net_profit`
- `arb-strategy/tests/composition.rs` — risk gate tests expect rejection again
- `apps/bot/src/telegram.rs` — chat_id numeric JSON + message truncation