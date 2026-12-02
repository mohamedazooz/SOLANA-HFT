# File Inventory

- `.env.example`
- `AGENTS.md`
- `Cargo.toml`
- `README.md`
- `PHASE-ABC-IMPLEMENTATION-REPORT.md`
- `PHASE-E-IMPLEMENTATION-REPORT.md`
- `PHASE-F-IMPLEMENTATION-REPORT.md`
- `HANDOFF.md`
- `POST-MERGE-AUDIT.md`
- `docs/00-project-overview-ar.md`
- `docs/01-architecture.md`
- `docs/02-workspace-and-crate-ownership.md`
- `docs/03-live-data-and-websocket.md`
- `docs/04-arbitrage-math-and-sizing.md`
- `docs/05-atomic-transaction.md`
- `docs/06-testing-and-quote-parity.md`
- `docs/07-risk-rejection-policy.md`
- `docs/08-observability-and-performance.md`
- `docs/09-security-and-operations.md`
- `docs/10-bot-operations.md`
- `docs/11-single-bin-flash-loan-sizing.md`
- `docs/12-cross-dex-opportunity-evaluation.md`
- `docs/15-execution-best-practices.md`
- `docs/16-boundary-aware-sizing.md`
- `docs/17-amm-models-and-fee-accounting.md`
- `docs/18-submission-lifecycle-and-realized-pnl.md`
- `docs/19-finalized-transaction-reconciliation.md`
- `docs/20-phase-e-performance-engineering.md`
- `docs/21-meteora-bin-array-engineering.md`
- `FOLLOW-UP-IMPLEMENTATION-REPORT.md`
- `docs/agents/multi-agent-plan.md`
- `docs/agents/review-checklist.md`
- `docs/agents/task-contract-template.md`
- `docs/kamino/00-index.md`
- `docs/kamino/01-source-review.md`
- `docs/kamino/02-borrow-repay-contract.md`
- `docs/kamino/03-fee-and-reserve-model.md`
- `docs/kamino/04-transaction-composition.md`
- `docs/kamino/05-atomicity-tests.md`
- `docs/meteora/00-index.md`
- `docs/meteora/01-protocol-model.md`
- `docs/meteora/02-accounts-pdas-bin-arrays.md`
- `docs/meteora/03-price-swap-and-fees.md`
- `docs/meteora/04-discovery-and-subscriptions.md`
- `docs/meteora/05-rust-sdk-and-instructions.md`
- `docs/meteora/06-two-pool-route.md`
- `docs/meteora/07-test-matrix.md`
- `docs/research/source-register.md`
- `docs/roadmap/phase-plan.md`
- `docs/roadmap/production-gates.md`
- `docs/adr/0001-production-ops-layer.md`
- `rust-toolchain.toml`

## Production operations layer (new source files)

- `crates/arb-executor/src/priority_fee.rs` — dynamic priority-fee estimator
- `crates/arb-executor/src/landing.rs` — measured landing EWMA + status interface
- `crates/arb-executor/src/metrics.rs` — Prometheus counters/gauges
- `crates/arb-state/src/reconcile.rs` — finalized-RPC reconciliation
- `apps/bot/src/submission_journal.rs` — pre-dispatch signature journal, durable correlation, and idempotent reconciliation state
- `apps/bot/src/realized_pnl_ledger.rs` — signature-keyed durable realized-PnL ledger
- `apps/bot/src/transaction_reconciliation.rs` — finalized V1 transaction identity, balance, fee, and tip reconciliation


## VPS deployment assets (Phase F)

- `deploy/vps/bootstrap-ubuntu-24.04.sh` — Ubuntu dependencies, Rust stable, service user and directories
- `deploy/vps/build-release.sh` — locked fmt/check/clippy/test/release gates
- `deploy/vps/install-binary.sh` — privileged release-binary install and service restart
- `deploy/vps/solana-hft.service` — hardened systemd unit
- `deploy/vps/config.shadow.example.json` — shadow-only runtime configuration template
- `deploy/vps/bot.env.example` — RPC/WebSocket and durable state environment template
