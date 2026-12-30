# Sprint 1 — Baseline Evidence

**Captured:** 2026-12-30  
**Source revision:** `2a9fbef0a004a6b3d325a01532ac97192a24cf73`  
**Sprint branch revision at capture:** `4c96231bc2cc489342508b287403cbe150f3ef4d`

## Repository and branch
- `main` resolved to `2a9fbef0a004a6b3d325a01532ac97192a24cf73`.
- Sprint branch: `sprint-1/mainnet-shadow-full-20261230`.
- Sprint branch HEAD: `4c96231bc2cc489342508b287403cbe150f3ef4d`.
- Only the Sprint plan document was committed on the Sprint branch.
- No PR was opened and no changes were made to `main`.

## GitHub Actions evidence for base SHA
Run IDs observed for push event:
- Architecture Boundaries: `52768287407` — success.
- Security Audit: `52768287352` — success.
- Transaction Compatibility: `52768287503` — success.
- DLMM Quote Tests: `52768287434` — success.
- Arbitrage Economics: `52768287339` — success.
- Rust CI: `52768287177` — success.
- Rust CI (second workflow): `52768287350` — success.
- Deploy to VPS: `52768287706` — workflow failed in the deploy job.
- Devnet smoke: `52768284962` — workflow failed; the GitHub job-list endpoint returned an empty job list, so root cause is **NOT VERIFIED**.

### VPS deploy failure — root cause established
The build job completed successfully:
- Format check passed.
- Clippy passed.
- Workspace tests passed.
- Release bot binary built.
- Artifact uploaded and downloaded successfully; SHA-256 reported by Actions:
  `00bb34aa2410284ef585dcf10c0a097eaa1a6ead6375b6afdfbdcd8686c7f2ae`.

The SSH deploy job then failed with:
- `fatal: write error: No space left on device`
- `fatal: fetch-pack: invalid index-pack output`
- SCP write to `/opt/solana-hft/bin/bot.new` failed.

Therefore the deployment failure is a **remote VPS storage-capacity failure**, not a Rust build, formatting, test, or artifact-generation failure. The deploy script attempts both `git fetch/pull` and binary SCP; both encountered the disk-space condition. No retry/deploy was attempted in this Sprint baseline capture. Before a separately authorized deployment, inspect filesystem/inodes, identify safe-to-remove caches/logs/old artifacts, preserve state, then verify free space before fetch and upload. Do not delete application state or user data as a shortcut.

## Historical Mainnet Shadow measurements — not a new run
From `docs/reports/PHASE-3-LIVE-FAULT-THROUGHPUT-COVERAGE-2026-12-30.md`:
- Account batch fetch p50 119ms / p95 601ms.
- Provider attempt total p50 128ms / p95 625ms.
- Snapshot assembly/validation CPU cost is much smaller than RPC fetch.
- Curated run reported 56.5 exact quotes/minute for its specific 50-route / 2-minute window; comparisons are window/provider-health dependent.
- Market funnel still had unresolved JUP/SOL stale deferrals, ZEC/SOL disconnected graph, ANT/USDC and NVDAx/SOL absent from local inventory, and WSOL/PUMP deferred.
- No claim of improved stale ratio or general throughput superiority was made.

From `docs/reports/MAINNET-SHADOW-READINESS-2026-12-30.md`:
- 22 exact evaluations; zero gross-positive and zero net-positive.
- Best gross result -275 lamports before external costs.
- No route reached transaction builder or simulation; simulation was disabled.
- Mainnet shadow was read-only, with no signing or submission.

## Knowledge base pin
`mohamedazooz/solana-info` `main` resolved to:
`ebbba93574ac872d1a788209885a776d67899927`.

Key source paths:
- `Solana-DeFi-Knowledge/AGENTS.md`
- `Solana-DeFi-Knowledge/KNOWLEDGE_INDEX.md`
- `Solana-DeFi-Knowledge/03-ARBITRAGE-HFT/PROTOCOL-QUOTE-MATH.md`
- `Solana-DeFi-Knowledge/03-ARBITRAGE-HFT/ATOMIC-ARBITRAGE-AND-FEE-LEDGER.md`
- `Solana-DeFi-Knowledge/03-ARBITRAGE-HFT/SOLANA-HFT-INTEGRATION.md`
- `Solana-DeFi-Knowledge/03-ARBITRAGE-HFT/HFT-FUNCTION-CATALOG.md`
- `Solana-DeFi-Knowledge/04-REFERENCES/SOURCE-VERSION-MANIFEST.md`

The earlier `knowledge-main/...` path is not the canonical path in the current repository tree. Do not use it for source lookup.

## Not yet executed by this Sprint
- No new local Rust test run was executed in this audit session.
- No new Mainnet Shadow process was started.
- No RPC endpoint was queried and no live quote was produced in this session.
- No simulation, signature, or transaction submission was performed.
- No VPS disk cleanup or deployment was attempted.
- Devnet smoke failure cause remains NOT VERIFIED.

This document records repository/CI evidence only. Historical run metrics above must not be represented as fresh Sprint measurements.
