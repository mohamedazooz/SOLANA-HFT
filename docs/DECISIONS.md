# DECISIONS — Architecture Decision Records (ADRs)

> **Status:** Phase 1 artifact — awaiting approval. Auto-append a new ADR for every architectural/library decision. Each ADR records context, options, decision, **online-research justification**, and consequences. Verified sources are cited; re-verify volatile numbers (tips, CU) at implementation time.

---

## ADR-0001 — Adopt a file-system-driven documentation OS
- **Status:** Proposed
- **Context:** Chat history is ephemeral; the repo already has 30+ docs but no canonical, auto-synced spec set, causing drift (e.g., D1/M4 BAMOS doc conflict).
- **Decision:** Maintain `PLAN/REQUIREMENTS/ARCHITECTURE(C4)/TASKS/DECISIONS/API_DOCS` + `CHANGELOG`/`README` as the source of truth; update them in the same change as code (zero-drift).
- **Research:** C4 model (context/containers/components) is the de-facto lightweight architecture notation; Mermaid renders it in Markdown without extra tooling.
- **Consequences:** Small per-task doc overhead; eliminates stale-doc decisions.

## ADR-0002 — Preserve core, add three layers (no rewrite)
- **Status:** Proposed
- **Context:** Core has real strengths (zero-sum settlement, journal-before-send, integer math, kill switch). A rewrite would discard verified correctness.
- **Decision:** Add (1) single cost model, (2) double-entry chain-bound ledger, (3) single execution path around the existing crates.
- **Research:** Strangler-fig / incremental migration is lower-risk than big-bang rewrite for correctness-critical systems.
- **Consequences:** Temporary duplication during migration; removed by Phase 3 gates.

## ADR-0003 — Reorganize into layered `hft-*` crates (Phase 3)
- **Status:** Proposed
- **Context:** `main.rs` (2895), `scan_multi.rs` (2797), `engine.rs` (1547) are tangled (P3); 3 RPC layers (P2); 7 simulators (P1).
- **Decision:** Split into `hft-core/protocols/market/costs/strategy/risk/tx/signer/submit/settle/rpc/obs` + `apps/hftd` (see PLAN §4). Rename in Phase 3 to avoid churn in Phases 0–2.
- **Research:** Clean/layered architecture with acyclic crate deps (already enforced) + single-responsibility modules; file-size limit (≤800 lines) keeps review/test tractable.
- **Consequences:** One-time rename cost; enforced by path-match + file-size gates.

## ADR-0004 — Toolchain: stay on edition 2021 / Rust 1.82 now; revisit 2024
- **Status:** Proposed
- **Context:** Workspace is `edition = "2021"`, `rust-version = "1.82"`, toolchain `stable`. Rust **2024 edition shipped in 1.85.0 (2025-02-20)** (Rust Edition Guide).
- **Decision:** Do **not** bump edition mid-program; keep 2021/1.82 for stability. Re-evaluate 2024 only after Phase 3, as a separate, tested change.
- **Research:** Rust Edition Guide (Rust 2024 = 1.85.0). Edition bumps are mechanical but wide; isolate from correctness work.
- **Consequences:** No edition-related churn during Phases 0–2.

## ADR-0005 — Secrets: KMS/secret manager, off disk & CI
- **Status:** Proposed (OD-5)
- **Context:** S2 keys on disk; S1 OAuth token in CI; OWASP warns against secrets in env/files/CI where avoidable.
- **Decision:** Production signer fetches key from KMS/HSM/secret manager; CI uses OIDC/workload-identity federation, no long-lived repo-write tokens; `gitleaks`+`audit`+`deny` gate CI.
- **Research:** OWASP Secrets Management Cheat Sheet — centralize, least-privilege, avoid env vars for secrets, harden CI/CD, rotate on suspected compromise, TLS everywhere.
- **Consequences:** Added infra dependency (KMS); eliminates disk/CI secret blast radius.

## ADR-0006 — Eliminate overloaded `0` semantics for caps
- **Status:** Proposed
- **Context:** `0` means "unlimited" for some caps but "strictest/disabled" for others (F1–F5, §10 hazard).
- **Decision:** Every cap is explicitly `UNLIMITED` or a value; validation rejects ambiguous `0`; a test asserts each cap's single documented meaning. `.env.example` already uses `UNLIMITED`.
- **Research:** Principle of least astonishment / fail-closed configuration; explicit sentinels prevent silent misconfiguration.
- **Consequences:** Stricter validation; clearer operator config.

## ADR-0007 — Single cost model with provenance
- **Status:** Proposed
- **Context:** A1 fixed fee; A2 fixed price; A3 config fallback; A5 no estimate-vs-actual.
- **Decision:** One `hft-costs` function used pre- and post-trade; every value carries `source + timestamp + slot`; store raw, derive valuation.
- **Research:** Solana fee model (base fee per signature + priority fee in `meta.fee`) and Compute Budget CU limits — values must be measured, not hardcoded (Solana docs: core/fees, core/runtime).
- **Consequences:** Reproducible economics; estimate≈actual becomes testable.

## ADR-0008 — Double-entry, chain-bound ledger
- **Status:** Proposed
- **Context:** R1 single `realized_pnl_lamports` derived from fixed valuation; history mutates with config.
- **Decision:** Double-entry ledger keyed by signature; zero-residual identity `Δwallet_SOL + fee_base + priority + tip + rent_delta = 0`; append-only; retain `loan_token_delta_raw`.
- **Research:** Double-entry bookkeeping + finalized (`getTransaction`) reconciliation is the standard for tamper-evident financial records.
- **Consequences:** Immutable, auditable PnL; residual≠0 triggers kill switch.

## ADR-0009 — One RPC client, one simulator, one submit path
- **Status:** Proposed
- **Context:** P1 (7 sims), P2 (3 RPC layers).
- **Decision:** `hft-rpc` (failover, metrics, rate limit) + single simulator + `hft-submit` (Jito/SWQoS/RPC, idempotency). Enforced by grep-gates (no `simulate`/`ureq`/`RpcClient` outside unified modules).
- **Research:** DRY + single-responsibility; idempotency keys prevent duplicate sends (FR-5.2).
- **Consequences:** "What is simulated is what is sent"; simpler ops.

## ADR-0010 — Data provider: Yellowstone primary, WS backup (OD-3)
- **Status:** Proposed
- **Context:** Standard PubSub lacks Geyser write-version; B1/B18 want stream-derived clock.
- **Decision:** Yellowstone/Geyser gRPC primary; WS PubSub backup; HTTP only for bootstrap/recovery/blockhash/sim/submit.
- **Research:** Triton Yellowstone / Chainstack WS-vs-Yellowstone / RPC Fast streaming comparisons (Appendix ج of the transformation plan). Re-verify endpoint specifics at build.
- **Consequences:** Lower latency + write-version fidelity; added gRPC dependency.

## ADR-0011 — Standardized operation result + sanitized logging
- **Status:** Proposed
- **Context:** No uniform result shape; risk of logging secrets.
- **Decision:** Every service returns `{ success, message, data?, errorCode? }`; centralized logger with `[INFO/START]`/`[SUCCESS]`(+ms)/`[ERROR]`(+code/stack), masking `password/token/secret/apiKey/authorization/creditCard/ssn → ***REDACTED***`.
- **Research:** OWASP Logging Cheat Sheet (sanitize, no secrets) + structured logging (`tracing` already in workspace).
- **Consequences:** Predictable error handling; audit-safe logs.

---

## References (verified)
- Rust Edition Guide — Rust 2024 = 1.85.0 (2025-02-20): `doc.rust-lang.org/edition-guide/rust-2024/`
- OWASP Secrets Management Cheat Sheet: `cheatsheetseries.owasp.org/.../Secrets_Management_Cheat_Sheet.html`
- OWASP Logging Cheat Sheet (sanitization).
- Solana docs — fees (`solana.com/docs/core/fees`), runtime/CU (`solana.com/docs/core/runtime`), Jito low-latency send.
- Repo audits: `INSTITUTIONAL-TRANSFORMATION-PLAN.md` (Appendix ج), `BLOCKERS-AUDIT.md`.

> Note: `websearch` was unavailable (HTTP 402) during Phase 1; sources above were fetched directly. Re-verify any volatile numeric (tip accounts, CU limits) against official docs at implementation time.