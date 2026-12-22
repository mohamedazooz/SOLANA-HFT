# SOLANA-HFT — Solana Atomic Arbitrage Engine

Rust workspace implementing atomic two-pool Solana arbitrage, including Meteora
DLMM <-> Raydium CPMM/CLMM routes funded by a Kamino KLend flash loan. The
repository includes protocol adapters, integer quote/math paths, bounded
sizing, transaction composition, ingestion/state, and bot operations.

**Scope:** Borrow token A -> DEX pool 1 swaps A->B -> DEX pool 2 swaps B->A -> repay A, all in one Solana Transaction v1 (up to 4,096 bytes), subject to the exact current protocol instruction rules.

This repository is not certified production-ready trading software and makes
no profitability guarantee. `Config::default` is fail-closed:
`AppMode::Shadow`, `enable_live_submit=false`, and
`SignerBackend::Disabled`. Selecting `MainnetBeta` only selects the cluster;
it does not authorize transaction submission. Live submission requires all
explicit authorization gates described below.

## Documentation (start here)

**Index:** [`docs/DOCUMENTATION.md`](docs/DOCUMENTATION.md) — single map for specs, audit (2026-12), protocols, and ops.

The canonical specification set lives in `docs/`:
1. `docs/PLAN.md` — master roadmap, phase ordering + gates, target crate layout
2. `docs/REQUIREMENTS.md` — business analysis, roles, user stories, acceptance criteria (Given/When/Then), open decisions
3. `docs/ARCHITECTURE.md` — C4 model (Context / Containers / Components) in Mermaid
4. `docs/TASKS.md` — granular task tracker (mapped to audit IDs)
5. `docs/DECISIONS.md` — ADRs with research justification
6. `docs/API_DOCS.md` — interfaces, standardized result contract, config schema, error codes
7. `CHANGELOG.md` — chronological change log

Current code audit (discovery / hot path / profit): [`docs/audit/`](docs/audit/README.md). Historical plans: [`docs/archive/`](docs/archive/README.md).

## Read in this order
1. `AGENTS.md`
2. `docs/00-project-overview-ar.md`
3. `docs/01-architecture.md`
4. `docs/02-workspace-and-crate-ownership.md`
5. `docs/meteora/00-index.md` and the verified protocol KB `docs/knowledge/protocols/meteora-dlmm/README.md`
6. `docs/kamino/00-index.md`
7. `docs/11-single-bin-flash-loan-sizing.md` (single-bin flash-loan sizing model: `Δ*`)
8. `docs/12-cross-dex-opportunity-evaluation.md` (4-stage opportunity funnel: marginal filter, absolute-profit sizing, net-profit hurdle with dynamic Jito tip, EV ranking)
9. `docs/agents/multi-agent-plan.md`
10. `docs/14-dlmm-raydium-cpmm-route.md` (cross-DEX DLMM <-> Raydium CPMM route)
11. `docs/15-execution-best-practices.md` (execution best practices from Jito/Solana sources, mapped to code status)
12. `docs/16-boundary-aware-sizing.md` (BAMOS boundary-aware candidate generation and validation)
13. `docs/17-amm-models-and-fee-accounting.md` (separate DLMM/CPMM/CLMM/DAMM v2 curve and fee semantics)
14. `docs/20-phase-e-performance-engineering.md` (measured hot-path optimization and Phase E gates)
15. `docs/21-meteora-bin-array-engineering.md` (BinArray geometry, active-bin direction, bitmap and hash-index policy)
16. `docs/reports/HANDOFF.md` (current VPS setup, safety posture and next-agent contract)
17. `docs/roadmap/phase-plan.md`
18. `docs/adr/0002-landing-aware-ranking-and-feed-batching.md` (landing-aware sizing + bounded WebSocket batches)
19. `docs/agents/layering-execution/` (plan + agents L1–L4) + `docs/adr/0004-multi-source-write-version-and-feed-merge.md` (gRPC/WS layering)

## Latest implementation work

See [`docs/reports/DEVNET-EXECUTION-REPORT-2026-12-06.md`](docs/reports/DEVNET-EXECUTION-REPORT-2026-12-06.md) for the institutional transformation summary, updated environment contract (`.env.example`), Devnet setup fixes, and verified Devnet flash-loan execution proof (`+2,958,935 lamports` net realized profit). See [`docs/runbooks/institutional-ops.md`](docs/runbooks/institutional-ops.md) and [`docs/adr/0003-institutional-architecture.md`](docs/adr/0003-institutional-architecture.md) for operational runbooks and architectural decisions. For earlier milestone history, see `docs/reports/PHASE-ABC-IMPLEMENTATION-REPORT.md`, `docs/reports/PHASE-E-IMPLEMENTATION-REPORT.md`, `docs/reports/PHASE-F-IMPLEMENTATION-REPORT.md`, and `docs/reports/HANDOFF.md`.

## Running the bot

```bash
cargo build --release -p bot
# Omit --config to use the built-in safe defaults. There is no repo-root config.json.
# Shadow example, if a file is required: deploy/vps/config.shadow.example.json
# (replace the wallet placeholder before use).
RUST_LOG=info ./target/release/bot --once
```

The binary is a thin transport layer over the library crates: read-only and
shadow modes never hold signing material and never submit. Full operational
detail (modes, error classification, kill-switch behavior, known scope
limits): `docs/10-bot-operations.md`.

## Production operations layer

The library + bot now include the operational loop required by the production
gates, without moving I/O into protocol crates:

- **Dynamic priority fee** from `getRecentPrioritizationFees` (percentile,
  micro-lamports/CU → v1 total lamports, hard-capped).
- **Measured landing probability** as a fee-bucketed EWMA from
  `getSignatureStatuses` / `getBundleStatuses`; the configurable
  `landing_prior_bps` (default 2,500 bps) is used until enough finalized
  observations exist. EV influences sizing order only; the risk gate remains
  the admission authority.
- **Rolling trade-rate limit** (`RiskLedger`) composed with the stateless
  risk gate. Daily/hourly financial-loss limits were intentionally removed;
  realized PnL is recorded for observability only. Technical protections
  (kill switch, stale-data and duplicate rejection, simulation gate) remain.
- **Finalized-RPC reconciliation** every N cycles; a divergence invalidates
  the local view and rebuilds it before quoting resumes.
- **Prometheus metrics** at an optional `host:port`
  (`METRICS_BIND`), covering cycles, opportunities, simulations,
  submissions/bundles, landings/failures, risk rejections, state uncertainty,
  reconciliation mismatches, priority fee and net profit.

See `docs/adr/0001-production-ops-layer.md` for the interfaces and exact
defaults. These features do **not** replace the production gates: shadow soak,
provider fault-injection, independent review and human approval are still
required. **The code default is fail-closed:** `AppMode::Shadow` with
`enable_live_submit=false` and `SignerBackend::Disabled` (`Config::default`
in `crates/arb-config`). **Mainnet live submission is hard-disabled**
(`MAINNET_LIVE_EXECUTION_DISABLED`) in both config validation and the
executor policy — no combination of `SOLANA_CLUSTER=mainnet-beta`,
`APP_MODE=production`, `ENABLE_LIVE_SUBMIT=true`, signer, or
`I_UNDERSTAND_LIVE_TRADING=1` can enable it. Devnet live submission still
requires ALL of: `APP_MODE=production` (or canary),
`ENABLE_LIVE_SUBMIT=true`, an enabled signer backend, and the explicit
`I_UNDERSTAND_LIVE_TRADING=1` acknowledgment — any one missing is a hard
config-validation error. Borrow size has no arbitrary strategic cap; it is
bounded only by live reserve liquidity and protocol/transaction limits.
Legacy live aliases (`DRY_RUN=false`, `LIVE`, `EXECUTE_LIVE`,
`SOLANA_LIVE_EXECUTION`, `ARB_LIVE`, `ARB_MODE=live`) are inert: they never
escalate the mode or grant submission authority. `APP_MODE=shadow` or
`APP_MODE=read-only` stays simulation-only. `ENABLE_LIVE_SUBMIT=false`
also keeps submission off. `CONFIG_PROFILE=shadow` changes the mode to
Shadow and sets `enable_live_submit=false`.

## Ubuntu 24.04 VPS handoff

The supported shadow deployment starter lives in `deploy/vps/`. Run
`sudo deploy/vps/bootstrap-ubuntu-24.04.sh`, edit `/etc/solana-hft/config.json`
and `/etc/solana-hft/bot.env`, then run `deploy/vps/build-release.sh` as the
non-root build user. Only after fmt/check/clippy/test/build all pass, install
with `sudo deploy/vps/install-binary.sh`. The systemd unit runs with a dedicated
user and durable state under `/var/lib/solana-hft`. See `docs/reports/HANDOFF.md`.

The VPS template is shadow-only: `APP_MODE=shadow`, `SIGNER_BACKEND=disabled`,
`ENABLE_LIVE_SUBMIT=false`. Do not place RPC credentials or keypairs in Git.

## Non-negotiable principles
- Raw integer token units only in financial paths; no floating point.
- DLMM quotes must traverse bins and apply current fee/token semantics.
- One ingestion/state layer; protocol adapters do not open RPC or WebSocket connections.
- No stale-state fallback, guessed account metas, hard-coded dynamic fees, or silent Token-2022 assumptions.
- Every quote carries slot/provenance, traversed bins, required accounts and fee breakdown.
- Simulate the final compiled transaction; a quote simulation is not a guarantee of landing.
- Live submit is off by default: `AppMode::Shadow` with `enable_live_submit=false` and a disabled signer. Submission requires Production/canary mode, `ENABLE_LIVE_SUBMIT=true`, an enabled signer backend, and `I_UNDERSTAND_LIVE_TRADING=1`. Shadow and read-only modes do not submit.

## Important protocol caveat
Meteora's public developer documentation describes the DLMM account model and SDK integrations, but the on-chain program source is not publicly open-sourced in the developer guide. Pin and verify the deployed program ID, IDL and SDK commit. Do not assume off-chain Rust helpers are suitable for on-chain CPI.


## Submission journal and realized accounting status

The bot now persists signed Transaction V1 signatures before network dispatch, correlates Jito bundles to the locally extracted signature, waits for finalized signature status, fetches `getTransaction` with V1 support, reconciles exact loan-ATA token deltas plus actual fees/tips and wallet SOL balance movements, and writes an idempotent signature-keyed realized-PnL ledger. See [`docs/19-finalized-transaction-reconciliation.md`](docs/19-finalized-transaction-reconciliation.md) for the accounting invariants and remaining safety gates. The configured loan-mint valuation still needs a freshness-bounded oracle for non-WSOL assets. With the default disabled signer, a live policy fails closed: dispatch reports that no submitter is configured.

## Discovery and Flash Sizing guide

See [`docs/audit/dalil.md`](docs/audit/dalil.md) (English) and [`docs/guides/dalil-ar.md`](docs/guides/dalil-ar.md) (Arabic) for discovery, snapshots, flash sizing, and funnel stages.
