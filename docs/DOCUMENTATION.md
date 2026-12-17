# SOLANA-HFT — Documentation Index

**Last updated:** 2026-12-17

This index is the entry point for engineering, protocol, operations and audit documentation. Use current implementation documents first; treat archive material and old reports as historical evidence, not current configuration.

## 1. Start here

| Document | Purpose |
|---|---|
| [`../README.md`](../README.md) | Project overview, safety posture, local build and validation |
| [`../AGENTS.md`](../AGENTS.md) | Mandatory repository and engineering rules |
| [`00-project-overview-ar.md`](00-project-overview-ar.md) | Arabic project overview |
| [`01-architecture.md`](01-architecture.md) | Current high-level architecture |
| [`02-workspace-and-crate-ownership.md`](02-workspace-and-crate-ownership.md) | Workspace and crate boundaries |
| [`audit/README.md`](audit/README.md) | Current audit bundle |
| [`audit/dalil.md`](audit/dalil.md) | Discovery, snapshots, profit accounting and hot path |
| [`guides/dalil-ar.md`](guides/dalil-ar.md) | Arabic companion guide |
| [`reports/HANDOFF.md`](reports/HANDOFF.md) | VPS handoff, safety posture and next-agent contract |

## 2. Architecture and design

| Document | Purpose |
|---|---|
| [`PLAN.md`](PLAN.md) | Roadmap and phase ordering |
| [`REQUIREMENTS.md`](REQUIREMENTS.md) | Acceptance criteria and open decisions |
| [`ARCHITECTURE.md`](ARCHITECTURE.md) | C4 proposal; compare with implemented architecture docs |
| [`architecture/SYSTEM_OVERVIEW.md`](architecture/SYSTEM_OVERVIEW.md) | Off-chain bot and on-chain trust boundaries |
| [`architecture/ONCHAIN_OFFCHAIN_BOUNDARIES.md`](architecture/ONCHAIN_OFFCHAIN_BOUNDARIES.md) | On-chain/off-chain responsibilities |
| [`architecture/CRATE_AND_MODULE_LAYOUT.md`](architecture/CRATE_AND_MODULE_LAYOUT.md) | Implemented crate and module ownership |
| [`architecture/RECOMMENDED_EVOLUTION.md`](architecture/RECOMMENDED_EVOLUTION.md) | Feed and architecture evolution constraints |
| [`DECISIONS.md`](DECISIONS.md) | Decision-record index |
| [`adr/`](adr/) | Architecture decision records |
| [`TASKS.md`](TASKS.md) | Engineering task tracker |
| [`API_DOCS.md`](API_DOCS.md) | Interfaces, configuration and error contracts |

## 3. Scanner, route evaluation and reliability

| Document | Purpose |
|---|---|
| [`14-multi-dex-scanner.md`](14-multi-dex-scanner.md) | Multi-DEX inventory, snapshots, WebSocket service and exact quote flow |
| [`SCANNER_RELIABILITY_TODO.md`](SCANNER_RELIABILITY_TODO.md) | Implemented scanner changes, CI/Devnet evidence gates and outstanding reliability work |
| [`12-cross-dex-opportunity-evaluation.md`](12-cross-dex-opportunity-evaluation.md) | Candidate funnel, sizing and net-profit admission |
| [`03-live-data-and-websocket.md`](03-live-data-and-websocket.md) | Feed lifecycle and live data model |
| [`WEBSOCKET_SNAPSHOT_ARCHITECTURE.md`](WEBSOCKET_SNAPSHOT_ARCHITECTURE.md) | Snapshot consistency and notification semantics |
| [`07-risk-rejection-policy.md`](07-risk-rejection-policy.md) | Risk rejection codes and fail-closed policy |
| [`15-execution-best-practices.md`](15-execution-best-practices.md) | Execution best practices and implementation mapping |
| [`20-phase-e-performance-engineering.md`](20-phase-e-performance-engineering.md) | Performance engineering and measurement gates |
| [`21-meteora-bin-array-engineering.md`](21-meteora-bin-array-engineering.md) | DLMM BinArray geometry and dependency handling |

**Metric interpretation:** discovered pools, candidate routes, schedulable routes, hydrated routes, queued quotes, in-flight quotes, exact quote outcomes, fully-costed candidates, simulations, submissions and landed transactions are distinct counters. Subscription ACKs are not account notifications. Do not describe quote-decision latency as transaction landing latency.

## 4. Mathematics, sizing and protocol accounting

| Area | Reference |
|---|---|
| Arbitrage math | [`04-arbitrage-math-and-sizing.md`](04-arbitrage-math-and-sizing.md) |
| Flash-loan sizing | [`11-single-bin-flash-loan-sizing.md`](11-single-bin-flash-loan-sizing.md) |
| Boundary-aware sizing | [`16-boundary-aware-sizing.md`](16-boundary-aware-sizing.md) |
| AMM curve and fee models | [`17-amm-models-and-fee-accounting.md`](17-amm-models-and-fee-accounting.md) |
| Flash-loan execution | [`FLASH_LOAN_EXECUTION.md`](FLASH_LOAN_EXECUTION.md) |
| Realized reconciliation | [`19-finalized-transaction-reconciliation.md`](19-finalized-transaction-reconciliation.md) |

Protocol references:
- Meteora DLMM: [`meteora/00-index.md`](meteora/00-index.md) and [`knowledge/protocols/meteora-dlmm/README.md`](knowledge/protocols/meteora-dlmm/README.md)
- Kamino kLend: [`kamino/00-index.md`](kamino/00-index.md)
- Raydium: adapter notes and upstream references linked from [`14-multi-dex-scanner.md`](14-multi-dex-scanner.md)
- Vendor/RPC research: [`knowledge/dysnix/README.md`](knowledge/dysnix/README.md); vendor material is research context, not a substitute for protocol behavior or the production WebSocket feed.

## 5. Operations and release gates

| Document | Purpose |
|---|---|
| [`10-bot-operations.md`](10-bot-operations.md) | Runtime modes, alerts, kill switch and operational behavior |
| [`runbooks/institutional-ops.md`](runbooks/institutional-ops.md) | Deployment and monitoring |
| [`runbooks/canary-mainnet.md`](runbooks/canary-mainnet.md) | Shadow-to-canary release gates |
| [`reports/DEVNET-EXECUTION-REPORT-2026-12-06.md`](reports/DEVNET-EXECUTION-REPORT-2026-12-06.md) | Historical Devnet execution report |
| [`adr/0003-institutional-architecture.md`](adr/0003-institutional-architecture.md) | Operational architecture decision |
| [`../.github/workflows/`](../.github/workflows/) | CI, security, economics, compatibility and controlled smoke workflows |

**Release rule:** unit tests, static checks, a positive quote or a successful RPC connection are not substitutes for complete transaction simulation, dependency/subscription coverage, a fresh Devnet artifact, and explicit human approval for any live canary.

## 6. Audit and historical material

- Current code audits: [`audit/`](audit/)
- Historical plans and superseded reviews: [`archive/README.md`](archive/README.md)
- Earlier phase reports: [`reports/`](reports/)

Do not apply an archived recommendation until it has been checked against current code and current protocol SDK/program behavior.
