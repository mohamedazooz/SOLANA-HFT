# SOLANA-HFT — Documentation Index

**Last updated:** 2026-12-07  
Use this file as the single entry point. Older scattered audits at the repo root were removed to avoid confusion.

## 1. Start here (operators & agents)

| Doc | Purpose |
|-----|---------|
| [`../AGENTS.md`](../AGENTS.md) | Mandatory agent/engineering rules |
| [`../README.md`](../README.md) | Build, run, safety gates |
| [`audit/dalil.md`](audit/dalil.md) | Discovery, snapshot, profit, hot path (English) |
| [`guides/dalil-ar.md`](guides/dalil-ar.md) | Same topics — deep Arabic narrative |
| [`reports/HANDOFF.md`](reports/HANDOFF.md) | VPS shadow deployment contract |

## 2. Specification set (roadmap & design)

| Doc | Purpose |
|-----|---------|
| [`PLAN.md`](PLAN.md) | Master roadmap and phases |
| [`REQUIREMENTS.md`](REQUIREMENTS.md) | Acceptance criteria |
| [`ARCHITECTURE.md`](ARCHITECTURE.md) | C4 / Mermaid system model |
| [`audit/RUNTIME_ARCHITECTURE.md`](audit/RUNTIME_ARCHITECTURE.md) | **Code-mapped** on-chain / off-chain / hot path |
| [`TASKS.md`](TASKS.md) | Work tracker |
| [`DECISIONS.md`](DECISIONS.md) | ADR index |
| [`API_DOCS.md`](API_DOCS.md) | Config schema, errors, interfaces |

## 3. December 2026 audit (implementation truth)

| Doc | Purpose |
|-----|---------|
| [`audit/README.md`](audit/README.md) | Audit bundle index |
| [`audit/DISCOVERY_AUDIT.md`](audit/DISCOVERY_AUDIT.md) | Hidden gates, funnel, blockers |
| [`audit/HOT_PATH_AUDIT.md`](audit/HOT_PATH_AUDIT.md) | Latency path & metrics |
| [`audit/KNOWN_LIMITATIONS.md`](audit/KNOWN_LIMITATIONS.md) | Unverified / unsupported |
| [`audit/TEST_REPORT.md`](audit/TEST_REPORT.md) | Commands & test evidence |

## 4. Protocol & math deep dives

| Area | Index |
|------|--------|
| Meteora DLMM | [`meteora/00-index.md`](meteora/00-index.md) |
| Kamino kLend | [`kamino/00-index.md`](kamino/00-index.md) |
| Opportunity funnel | [`12-cross-dex-opportunity-evaluation.md`](12-cross-dex-opportunity-evaluation.md) |
| Risk policy | [`07-risk-rejection-policy.md`](07-risk-rejection-policy.md) |
| WebSocket / snapshot | [`03-live-data-and-websocket.md`](03-live-data-and-websocket.md), [`WEBSOCKET_SNAPSHOT_ARCHITECTURE.md`](WEBSOCKET_SNAPSHOT_ARCHITECTURE.md) |

## 5. Operations & milestones

| Doc | Purpose |
|-----|---------|
| [`runbooks/institutional-ops.md`](runbooks/institutional-ops.md) | Institutional ops |
| [`reports/DEVNET-EXECUTION-REPORT-2026-12-06.md`](reports/DEVNET-EXECUTION-REPORT-2026-12-06.md) | Devnet execution proof |
| [`adr/0003-institutional-architecture.md`](adr/0003-institutional-architecture.md) | Institutional ADR |

## 6. Archive (historical only)

Superseded audits and plans: [`archive/README.md`](archive/README.md). Do not implement from archive without verifying against current code.