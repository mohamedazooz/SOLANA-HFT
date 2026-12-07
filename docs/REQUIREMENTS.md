# REQUIREMENTS — Business Analysis & Acceptance Criteria

> **Status:** Phase 1 artifact — requirements baseline. Source: repo survey + `docs/archive/` audits + `docs/audit/DISCOVERY_AUDIT.md`. IDs in **bold** (S/A/P/R/D/F/C/M) trace to audit tables where applicable.

---

## 1. Business Context

A Solana atomic-arbitrage engine that borrows via a Kamino kLend flash loan, swaps across two DEX pools, repays, and keeps the spread — all in one Transaction v1. The engine has a sound layered core but **cannot yet be trusted with institutional capital**: it cannot guarantee reproducible accounting, has no single execution path, and has security/continuity gaps. The program converts it into an institutional-grade system **without a rewrite**.

### Goals
- **G1 Reproducible accounting:** PnL derivable from finalized chain data; zero residual; history immutable under config change.
- **G2 One path:** one simulator / RPC client / submit path everywhere.
- **G3 Safety:** secrets off disk & CI; halt-by-default; provably-gated live submission; no duplicate sends.
- **G4 Performance:** measured, published latency/cost budget with before/after evidence.
- **G5 Governance:** shadow + canary evidence and written go/no-go before real capital.

### Non-goals
- No rewrite of protocol math; no new DEX beyond current adapters in this program; no multi-host consensus ledger (single-process durability only, documented).

---

## 2. User Roles

| Role | Needs | Primary docs/views |
|---|---|---|
| **Financial Officer** | Capital limits, daily-loss cap, go/no-go evidence, numeraire | PLAN, REQUIREMENTS §Open Decisions, reports |
| **Operator** | Run modes, kill switch, config, runbooks | README, docs/10, docs/runbooks |
| **Security Auditor** | Secret handling, CI hardening, audit trail | ARCHITECTURE, DECISIONS (ADR-0005), docs/security |
| **Quant/Strategy Dev** | Cost model, sizing, EV, quote parity | docs/04, docs/12, hft-costs/hft-strategy |
| **Protocol Dev** | Adapter correctness, instruction rules | hft-protocols, docs/17, docs/21/22 |
| **SRE/Observer** | Metrics, alerts, latency, reconciliation | hft-obs, docs/08, API_DOCS |

---

## 3. User Stories (epic → story)

- **US-ACC (Accounting):** As a Financial Officer, I want every trade's PnL reproducible from finalized chain data so that reported numbers never change when config changes. (→ A1–A5, R1)
- **US-SAFE (Safety):** As a Security Auditor, I want no secrets on disk/CI and live submission impossible unless 3 independent flags agree, so a single mistake cannot move real funds. (→ S1–S6, F1–F5)
- **US-PATH (One path):** As a Quant Dev, I want one simulator/RPC/submit path so that what is simulated is exactly what is sent. (→ P1–P3)
- **US-DISC (Discovery):** As an Operator, I want the bot to discover opportunities by default (not empty loops) so the system actually trades in shadow. (→ D1–D8)
- **US-CONT (Continuity):** As an SRE, I want the pipeline to self-recover from backpressure/uncertainty so trading resumes without manual restart. (→ C1–C4)
- **US-PERF (Performance):** As an SRE, I want a published latency/cost budget with measured before/after so optimization is evidence-based. (→ B1–B22)
- **US-GOV (Governance):** As a Financial Officer, I want shadow/canary evidence and a written go/no-go gate before real capital.

---

## 4. Functional Requirements (traceable)

### Phase 0 — Security & Halt
- **FR-0.1 (S1):** Remove the external-agent workflow; no `curl | bash`, no repo write token, no OAuth secret in CI. *Given* a protected branch, *When* CI runs, *Then* no job executes unmanaged remote scripts or holds repo-write/OAuth secrets.
- **FR-0.2 (S2/S4):** No keypair loaded from a plaintext file in production; keys come from KMS/secret manager. *Given* production mode, *When* a signer is required, *Then* `load_keypair(path)` is unused and key material is fetched from the secret manager.
- **FR-0.3 (S3/S6):** CI runs `gitleaks` + `cargo audit` + `cargo deny`. *Given* a push/PR, *When* a secret or high vuln exists, *Then* CI fails.
- **FR-0.4 (S5):** Live submit requires `APP_MODE∈{canary,production}` AND `ENABLE_LIVE_SUBMIT=true` AND an explicit signer AND no engaged kill switch. *Given* any incomplete combination, *When* a submit is attempted, *Then* it is rejected before any transport call (proven by test).
- **FR-0.5 (F1–F5):** Financial caps are explicit (`UNLIMITED` or a value); ambiguous `0` rejected by validation. *Given* `max_priority_fee_lamports`/`max_tip_lamports`/`max_slippage_bps`/`max_notional_raw`/`max_daily_loss_lamports`, *When* value is ambiguous `0`, *Then* config validation fails with a clear error.
- **FR-0.6 (D4/C4):** `max_slot_skew` default is a small positive (2–4), not `0`, to avoid the HTTP-refresh loop.

### Phase 1 — Accounting
- **FR-1.1 (A1):** Base fee = `num_signatures × 5000` (incl. precompiles). *Given* a 2-signature tx, *When* fee computed, *Then* `base_fee = 10000`.
- **FR-1.2 (A2/A3/R1):** Valuation stored at send time; settlement uses stored valuation, never current config. *Given* a config change after send, *When* re-evaluated, *Then* no historical record changes.
- **FR-1.3:** Double-entry ledger; zero-residual identity `Δwallet_SOL + fee_base + priority + tip + rent_delta = 0` (priority inside `meta.fee`, not double-counted).
- **FR-1.4 (A4):** `compute_unit_limit` measured/set from simulation, not just max-checked.
- **FR-1.5 (A5):** Post-send actual automatically compared to pre-send estimate; drift surfaced.

### Phase 2 — Fees & Valuation
- **FR-2.1:** `EV(q) = p_land(bucket,tip)·[G(q) − C_landed(q)] − (1−p_land)·C_fail(q)`.
- **FR-2.2:** Jito tip from `getTipAccounts`, refreshed at startup + every ~60s (proposed 300s configurable).
- **FR-2.3:** `C_predicted(q)` vs `C_actual` ≈ 0 per component (devnet test).

### Phase 3 — Path Unification
- **FR-3.1 (P1):** Exactly one `simulate` (none outside tests).
- **FR-3.2 (P2):** Zero direct `ureq`/`RpcClient` outside `hft-rpc`.
- **FR-3.3 (P3):** No file > 800 lines; no operational logic in `examples/`; `cargo doc` matches code.
- **FR-3.4:** "Path-match" test passes on 100 random cases (bot vs scanner).

### Phase 4/5 — Speed & Continuity
- **FR-4.1 (C1–C3):** Pipeline self-recovers from backpressure/uncertainty without requiring reconnect; `has_current_snapshot` has a self-exit.
- **FR-4.2 (B1–B4):** Clock from stream, blockhash from slot-cache; discovery cached; reconcile/poll on separate workers.
- **FR-5.1:** Journal state machine `created→simulated→signed→journaled→dispatched→inflight→landed|expired|failed→settled`; restart resumes from last state.
- **FR-5.2:** Zero duplicate sends under random-disconnect chaos test.

### Phase 6 — Governance
- **FR-6.1:** ≥2-week shadow run, zero residual, before canary.
- **FR-6.2:** Written financial-officer approval before full operation.

---

## 5. Non-Functional Requirements

- **NFR-Security:** TLS everywhere; secrets never in env where avoidable (OWASP); least-privilege; sanitized logs (`password/token/secret/apiKey/authorization/creditCard/ssn → ***REDACTED***`).
- **NFR-Accounting:** 100% zero-residual on settlement sample; reproducibility under config change.
- **NFR-Performance:** published per-stage timing; P99 event-to-send budget (set after Phase 1 baseline); no perf change without before/after.
- **NFR-Reliability:** halt-by-default; no duplicate sends; defined provider-failure recovery time.
- **NFR-Maintainability:** files ≤ 800 lines; single path; `cargo fmt/check/clippy/test` green with `-D warnings`.
- **NFR-Observability:** `[INFO/START]`, `[SUCCESS]` (+duration ms), `[ERROR]` (+code/stack, sanitized) for every critical op; Prometheus metrics; alerts.

---

## 6. Edge Cases (must be tested)

- Failed transaction ⇒ fees only, no token delta.
- Zero tip; multi-signature tx; new ATA creation; Token-2022 transfer-fee extension (DLMM vs Raydium differ — A6).
- Loan fee exact in eval vs approximate in search (A7) ⇒ parity test required.
- Snapshot skew/staleness boundaries; fork/uncertainty ⇒ reject.
- Backpressure full ⇒ self-recovery (no permanent halt).
- Config change between send and settle ⇒ history unchanged.
- Ambiguous `0` caps ⇒ validation rejects.
- Restart mid-journal ⇒ resume from last persisted state.

---

## 7. Acceptance Criteria (Given/When/Then) — per gate

- **Phase 0 gate:** Given the repo, When CI + branch protection are audited, Then S1 file absent from protected branches, no valid old secret (rotation logged), `gitleaks`+`audit`+`deny` green, and a test proves live-submit rejection for every incomplete flag combination.
- **Phase 1 gate:** Given a settlement sample, When reconciled, Then 100% match with zero residual AND changing config changes zero historical records.
- **Phase 2 gate:** Given devnet trades, When predicted vs actual cost compared, Then per-component difference ≈ 0 and `p_land` stable per bucket.
- **Phase 3 gate:** Given 100 random cases, When bot and scanner paths compared, Then 100% match; and no `simulate`/`ureq`/`RpcClient` outside the unified modules; no file > 800 lines.
- **Phase 4 gate:** Given the instrumented pipeline, When run, Then a published per-stage timing report and a measured ≥2-provider difference exist with documented before/after.
- **Phase 5 gate:** Given a random-disconnect chaos test, When run, Then zero duplicate sends and all journal states covered.
- **Phase 6 gate:** Given a ≥2-week shadow run, When reviewed, Then zero residual and a written go/no-go is recorded.

---

## 8. Open Decisions (require user — block Phase 6, not 0–2)

| # | Decision | Options | Blocks |
|---|---|---|---|
| OD-1 | Capital & max daily loss | e.g. pilot size, `max_daily_loss_lamports` | Phase 6 |
| OD-2 | Numeraire | SOL vs loan-token vs USD-stable | Phase 2/6 |
| OD-3 | Data provider | Yellowstone primary + WS backup (recommended) vs RPC-only | Phase 4 |
| OD-4 | Submission mix | Jito bundles + SWQoS + RPC | Phase 5 |
| OD-5 | Key location | KMS/HSM (recommended) vs encrypted env | Phase 0 (S4) |
| OD-6 | Scanner fate | fold into `apps/hftd scan` (recommended) vs keep separate | Phase 3 |
| OD-7 | Compliance | jurisdiction / audit retention | Phase 6 |