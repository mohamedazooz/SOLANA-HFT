# Layering execution plan (Phases 1–6)

**Bundle:** [`layering-execution/`](README.md) · **Agents:** [`ROSTER.md`](ROSTER.md)

Related ADR: [`docs/adr/0004-multi-source-write-version-and-feed-merge.md`](../../adr/0004-multi-source-write-version-and-feed-merge.md).
Institutional baseline: [`docs/REQUIREMENTS.md`](../../REQUIREMENTS.md), [`docs/TASKS.md`](../../TASKS.md),
[`docs/adr/0003-institutional-architecture.md`](../../adr/0003-institutional-architecture.md).

---

## Executive summary | الملخص التنفيذي

**English.** The workspace layers **protocol purity** (adapters, quote, optimizer, tx) under
**transport and ops** (`apps/bot`, `arb-provider`, `arb-ingestion`, `arb-state`). Phases 1–6
deliver trustworthy accounting, honest economics, a single execution path, measured data
speed with **gRPC-primary / WS-fallback** continuity ([ADR 0004](../../adr/0004-multi-source-write-version-and-feed-merge.md)),
submission safety, and governance gates — without moving HTTP/WebSocket clients into protocol
crates (AGENTS.md #4/#7). Each phase has an owner path set and explicit acceptance criteria;
no phase enables live mainnet without human approval.

**العربية.** يُبنى المشروع بطبقات: crates البروتوكول تبقى نقية، بينما `apps/bot` وطبقات
المزود والـ ingestion/state تملك كل I/O. المراحل 1–6 تغطي المحاسبة، التكاليف، توحيد المسار،
دمج المصادر (ADR 0004)، استمرارية الإرسال، والحوكمة. التنفيذ الحي يبقى مقفولاً حتى موافقة بشرية.

---

## Ownership map (AGENTS.md)

| Layer | Crates / paths | Must not own |
|---|---|---|
| Types & config | `arb-types`, `arb-errors`, `arb-math`, `arb-config` | RPC/WS clients, DEX math |
| Transport | `arb-provider`, `apps/bot` | Protocol decode, quotes |
| Ingestion & state | `arb-ingestion`, `arb-state` | Instruction build, submission |
| Protocol adapters | Meteora, Raydium, Kamino, `arb-protocol-interface` | HTTP/WS |
| Quote & route | `arb-strategy`, optimizer paths | DEX formulas |
| Execution & risk | `arb-tx`, `arb-executor` | Live transport |
| Binary | `apps/bot` | Protocol PDA math |

Full crate list: [`docs/02-workspace-and-crate-ownership.md`](../../02-workspace-and-crate-ownership.md).

### Layering agents (this bundle)

| Phase focus | Agent (`name`) | Badge |
|-------------|----------------|-------|
| Ingest + merge | `layering-ingest-state` | L1 |
| Geyser gRPC | `layering-geyser-client` | L2 |
| Pools / venues | `layering-pool-venue` | L3 |
| QA / canary | `layering-qa-ops` | L4 |

See [`ROSTER.md`](ROSTER.md).

---

## Phase 1 — Accounting

**Owned paths:** costs, journal, ledger, executor metrics. **Status:** largely complete; maintain regressions.

## Phase 2 — Fees & valuation

**Owned paths:** strategy EV, landing tracker, Jito tip refresh. **ADR:** 0001, 0002.

## Phase 3 — Path unification

**Owned paths:** `PooledRpcTransport`, simulation consolidation. **ADR:** 0003.

## Phase 4 — Data, speed & multi-source merge

**Goal:** gRPC primary + WS fallback per ADR 0004; fair `next_events` budgets; `PoolBundleCache`.

**Owned paths:** `arb-ingestion`, `arb-state`, `apps/bot` feed/lifecycle/yellowstone/pool_bundle.

**Agents:** L1 + L2 + L3 primary.

## Phase 5 — Submission & continuity

**Owned paths:** journal, dispatch, failover. Journal resume + no duplicate sends under chaos.

## Phase 6 — Risk & governance

**Owned paths:** `arb-config`, risk, runbooks. Canary: [`docs/runbooks/canary-mainnet.md`](../../runbooks/canary-mainnet.md). **Agent:** L4.

---

## Cross-phase verification (every merge)

| Check | Command |
|---|---|
| Format | `cargo fmt --all -- --check` |
| Tests | `cargo test --workspace` |
| Lint | `cargo clippy --workspace --all-targets -- -D warnings` |
| Docs | `CHANGELOG.md`, `docs/TASKS.md` when behavior changes |

---

## Document index

| Topic | Location |
|---|---|
| This bundle index | [`README.md`](README.md) |
| Agent roster | [`ROSTER.md`](ROSTER.md) |
| Multi-source merge | [ADR 0004](../../adr/0004-multi-source-write-version-and-feed-merge.md) |
| Legacy phase matrix | [`docs/roadmap/phase-plan.md`](../../roadmap/phase-plan.md) |
| Production gates | [`docs/roadmap/production-gates.md`](../../roadmap/production-gates.md) |
| Cursor subagents | [`.cursor/agents/layering/`](../../../.cursor/agents/layering/README.md) |