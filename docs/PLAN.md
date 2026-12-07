# PLAN — Master Execution Roadmap

> **Status:** Phase 1 (Research & Plan) artifact — awaiting user approval.
> **Scope of this plan:** "do all of it" = (A) institutional transformation, (B) critical-blocker remediation, (C) bootstrap the canonical documentation OS. No application code is written until this plan is approved (Plan-First Gate).
> **Source of truth:** this file is the master roadmap. See `docs/DOCUMENTATION.md` for the full map. Requirements: `docs/REQUIREMENTS.md`; C4: `docs/ARCHITECTURE.md`; code runtime map: `docs/audit/RUNTIME_ARCHITECTURE.md`; blockers audit: `docs/audit/DISCOVERY_AUDIT.md`. Historical narratives: `docs/archive/`.

---

## 1. Objective

Turn the current (good but not institutional) arbitrage engine into a system that can run **real capital** with:
1. **On-chain-reconcilable accounting** — every trade's PnL is reproducible from finalized chain data, and historical records never change when config changes.
2. **A single execution path** — one simulator, one RPC client, one submit path used by every interface (bot, scanner, tools).
3. **Fault-tolerant security & operations** — secrets out of disk/CI, halt-by-default on uncertainty, no duplicate sends under chaos.

**Non-goal:** rewrite from scratch. The plan keeps the existing layered crates and adds three new layers around a preserved core.

---

## 2. Mandatory Phase Ordering & Gates

Ordering is fixed. **No real capital is opened before every phase gate passes.**

| Phase | Theme | Key exit gate | Depends on |
|---|---|---|---|
| **0** | Security & halt | S1/S2/S4 closed; secrets out of disk+CI; live-submit impossible unless 3 independent flags agree | — |
| **1** | Accounting (double-entry, chain-bound) | 100% zero-residual settlement match; zero historical records change on config change | P0 |
| **2** | Fees & valuation | `C_predicted(q)` ≈ `C_actual` per component on devnet; oracle/timestamp on every valuation | P1 |
| **3** | Path unification | One simulator, one RPC client, no file > 800 lines; "path-match" test 100% on random cases | P1 |
| **4** | Data & execution speed | Published per-stage timing + measured before/after; provider-failure recovery defined | P3 |
| **5** | Submission & continuity | Zero duplicate sends under random-disconnect chaos; all journal states covered | P2,P3 |
| **6** | Risk & governance | 2-week shadow run with zero residual; capital/daily-loss policy approved | P1,P2 |
| **7–8** | Observability & security (continuous) | Dashboards + alerts live; `cargo audit`/`cargo deny`/`gitleaks` green in CI | starts at P0 |
| **—** | Canary → Full | Drift within limit, zero residual for the canary window; written approval | P6 |

**Critical-blocker remediation is folded into phases** (not a separate track) per archived `docs/archive/BLOCKERS-AUDIT.md` §12 and current `docs/audit/DISCOVERY_AUDIT.md`:
- **Immediate (before any run):** F1–F5 (financial caps), D4 (`max_slot_skew`), C1–C2 (continuity) → Phase 0/5.
- **Before shadow:** D1–D3 (discovery works), D6–D8, env-constant externalization → Phase 0/4.
- **Before canary:** A1–A4, B5–B7, B1–B4 → Phase 1/2/4.
- **After canary:** D2 (auto-discovery), C8 (parallelism), B8 → Phase 4.

---

## 3. Milestones (summary)

- **M0 — Safety baseline (end of Phase 0):** no external-agent workflow, no keypair on disk in prod, secret scanning + supply-chain audit in CI, live path provably gated.
- **M1 — Trustworthy accounting (Phase 1):** double-entry ledger replaces `realized_pnl_lamports`; zero-residual test green.
- **M2 — Honest economics (Phase 2):** single cost model with sourced/timestamped fees + oracle; estimate≈actual.
- **M3 — One path (Phase 3):** unified `hft-rpc`/`hft-tx`/simulator; file-size + duplication gates green.
- **M4 — Fast & resilient (Phases 4–5):** measured latency budget; chaos-tested submission with no duplicates.
- **M5 — Governance (Phase 6):** shadow + canary evidence pack; written go/no-go.

Full granular checklist: `docs/TASKS.md`.

---

## 4. Target Folder / Crate Structure

The target keeps the workspace model but reorganizes into a clean, layered `hft-*` set (see `docs/ARCHITECTURE.md` §Target and `docs/DECISIONS.md` ADR-0003). Mapping from current → target:

| Target crate | Responsibility | Source (current) |
|---|---|---|
| `hft-core` | types, integer math, U256, errors | arb-types, arb-math, arb-errors |
| `hft-protocols` | DEX/flash-loan adapters (no I/O) | arb-meteora-dlmm, arb-raydium, arb-damm-v2, arb-kamino-klend, arb-protocol-interface |
| `hft-market` | gRPC/WS ingest, normalizer, store, matching | arb-ingestion, arb-state |
| **`hft-costs`** *(new)* | single cost model, oracle, fees, rent | from arb-strategy/engine/main |
| `hft-strategy` | candidate gen, optimal sizing, EV | arb-strategy (minus risk) |
| **`hft-risk`** *(new crate)* | limits, exposure, kill switch | from arb-strategy/risk.rs |
| `hft-tx` | tx build, CU tuning, ALT, v1 seal | arb-tx |
| **`hft-signer`** *(new process)* | signing w/ allowlist, key in KMS/HSM | new |
| `hft-submit` | Jito/SWQoS/RPC, retry, idempotency | arb-executor, main |
| **`hft-settle`** *(new)* | finalized settlement, double-entry | transaction_reconciliation, realized_pnl_ledger |
| **`hft-rpc`** *(new)* | one RPC client: failover, metrics, rate limit | arb-provider + rpc_call + scanner RpcClient |
| `hft-obs` | metrics, tracing, alerts | arb-executor/metrics |
| `apps/hftd` | single binary: run/shadow/replay/reconcile/scan | apps/bot (main, scanner, examples) |

> The rename is a **Phase 3** activity; Phases 0–2 operate on the current crate names to avoid churn. See ADR-0003.

### Current top-level structure (for reference)
```
apps/bot/            crates/arb-* (15 crates)     docs/ (00–22 + adr/agents/kamino/meteora/reports/research/roadmap/runbooks/security)
deploy/vps/          artifacts/  logs/  secrets/  .env.example  deny.toml  .gitleaks.toml  .pre-commit-config.yaml
```

---

## 5. Governing Principles (apply to every task)

1. **Single compute code** — one cost/fee/valuation function used pre- and post-trade.
2. **No value without provenance** — every price/fee/limit carries `source + timestamp + slot`.
3. **Store raw, derive valuation** — keep `loan_token_delta_raw`; never overwrite history.
4. **Halt-by-default on uncertainty** — unknown/uncertain state ⇒ reject, not guess.
5. **Measure before optimizing** — no perf change without a published before/after.
6. **Single path** — one simulator, one RPC client, one submit path.
7. **No secrets in repo/CI/logs** — centralized sanitized logging; KMS/HSM for keys.

---

## 6. Risks & Open Decisions

Open decisions requiring the user (financial/operational) are tracked in `docs/REQUIREMENTS.md` §Open Decisions (capital, max daily loss, numeraire, data provider, submission mix, key location, scanner fate, compliance). These block Phase 6, not Phases 0–2.