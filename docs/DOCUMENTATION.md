# SOLANA-HFT — Documentation Index

**Last updated:** 2026-12-08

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
| [`architecture/SYSTEM_OVERVIEW.md`](architecture/SYSTEM_OVERVIEW.md) | **Implemented** off-chain bot vs on-chain programs, trust boundaries |
| [`architecture/ONCHAIN_OFFCHAIN_BOUNDARIES.md`](architecture/ONCHAIN_OFFCHAIN_BOUNDARIES.md) | What stays off-chain; when a custom program would need an ADR |
| [`architecture/CRATE_AND_MODULE_LAYOUT.md`](architecture/CRATE_AND_MODULE_LAYOUT.md) | Current `arb-*` crates vs rejected `hft-*` rename; layering agents |
| [`architecture/RECOMMENDED_EVOLUTION.md`](architecture/RECOMMENDED_EVOLUTION.md) | WebSocket now; gRPC/shreds only after a human gate |
| [`ARCHITECTURE.md`](ARCHITECTURE.md) | C4 proposal (`hft-*` names). Not the Cargo member list |
| [`audit/RUNTIME_ARCHITECTURE.md`](audit/RUNTIME_ARCHITECTURE.md) | **Code-mapped** on-chain / off-chain / hot path |
| [`TASKS.md`](TASKS.md) | Work tracker |
| [`DECISIONS.md`](DECISIONS.md) | ADR index |
| [`agents/layering-execution/`](agents/layering-execution/README.md) | **Layering bundle:** plan + roster L1–L4 + ADR 0004 ingest |
| [`adr/0004-multi-source-write-version-and-feed-merge.md`](adr/0004-multi-source-write-version-and-feed-merge.md) | WS/gRPC merge and feed budgeting |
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
| Meteora DLMM | [`meteora/00-index.md`](meteora/00-index.md). Verified protocol KB: [`knowledge/protocols/meteora-dlmm/README.md`](knowledge/protocols/meteora-dlmm/README.md) |
| Kamino kLend | [`kamino/00-index.md`](kamino/00-index.md) |
| Opportunity funnel | [`12-cross-dex-opportunity-evaluation.md`](12-cross-dex-opportunity-evaluation.md) |
| Opportunity discovery plan | [`23-opportunity-discovery-and-execution-plan.md`](23-opportunity-discovery-and-execution-plan.md) |
| Risk policy | [`07-risk-rejection-policy.md`](07-risk-rejection-policy.md) |
| WebSocket / snapshot | [`03-live-data-and-websocket.md`](03-live-data-and-websocket.md), [`WEBSOCKET_SNAPSHOT_ARCHITECTURE.md`](WEBSOCKET_SNAPSHOT_ARCHITECTURE.md) |
| Dysnix / RPC Fast research | [`knowledge/dysnix/README.md`](knowledge/dysnix/README.md) — vendor claims only; WebSocket stays the production feed |

## 5. Operations & milestones

| Doc | Purpose |
|-----|---------|
| [`runbooks/institutional-ops.md`](runbooks/institutional-ops.md) | Institutional ops |
| [`runbooks/canary-mainnet.md`](runbooks/canary-mainnet.md) | Shadow → canary → live gates |
| [`reports/DEVNET-EXECUTION-REPORT-2026-12-06.md`](reports/DEVNET-EXECUTION-REPORT-2026-12-06.md) | Devnet execution proof |
| [`adr/0003-institutional-architecture.md`](adr/0003-institutional-architecture.md) | Institutional ADR |

## 6. Archive (historical only)

Superseded audits and plans: [`archive/README.md`](archive/README.md). Do not implement from archive without verifying against current code.