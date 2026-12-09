# Multi-Agent Work Allocation

## Layering execution bundle (Dec 2026)

Four **numbered** Cursor subagents under [`.cursor/agents/layering/`](../../.cursor/agents/layering/README.md)
with docs in [`layering-execution/`](layering-execution/README.md) (**L1–L4**, names `layering-*`).
Use that roster for ingest/gRPC/pool/QA workstreams; this file remains the **general** crate ownership map.

---

## Agent 0 — Architecture Owner / Integrator
Owns interfaces, ADRs, workspace integration and final review. One owner only.

## Agent 1 — Meteora Research
Initially read-only; owns `docs/meteora/*` and source-register findings. Produces account map, math references, version pins and fixtures.

## Agent 2 — Ingestion and State
Owns `arb-ingestion` and `arb-state`. No protocol-specific quote math.

## Agent 3 — Meteora Adapter
Owns `arb-meteora-dlmm`. No RPC client, routing, flash-loan or executor logic.

## Agent 4 — Math and Optimizer
Owns `arb-math` and `arb-optimizer`. Calls protocol quote interface; does not duplicate DLMM math or build instructions.

## Agent 5 — Kamino
Owns flash-loan interface and Kamino adapter. No Meteora internals or global transaction orchestration.

## Agent 6 — Transaction, Simulation and Risk
Owns transaction compiler, simulation and risk gates. No independent DEX quote calculation and no live submission by default.

## Agent 7 — QA and Security
Owns parity tests, fuzzing, fixtures and dependency audits. Does not silently change production code owned by another agent.

Rules: one agent per crate at a time; shared interface changes require Agent 0 approval and ADR; tasks specify exact owned/forbidden paths; all work arrives as branch/patch plus evidence; no merge to main or live-mode enablement without human approval.

First wave should be read-only research in parallel. Integrate source findings and approve interfaces before parallel implementation.
