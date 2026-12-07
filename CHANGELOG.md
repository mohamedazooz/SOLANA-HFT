# Changelog

All notable changes to this project are documented here. Format: Keep a Changelog; versioning: SemVer. Newest first.

## [Unreleased]

### Changed — 2026-12-07 (Documentation consolidation)
- **Docs:** Single entry point [`docs/DOCUMENTATION.md`](docs/DOCUMENTATION.md). December audit bundle moved to [`docs/audit/`](docs/audit/README.md). Arabic guide: [`docs/guides/dalil-ar.md`](docs/guides/dalil-ar.md). Superseded root audits and old reports archived under [`docs/archive/`](docs/archive/README.md). Root [`dalil.md`](dalil.md) is a redirect only.

### Added
- Workflow demonstration: git push triggers VPS deployment pipeline

### Added — 2026-12-06 (Phase 1 settlement edge tests, T1.6 + T1.7)
- **Tests (`arb-strategy::costs`)**: failed-tx settles fees only with zero residual (multi-sig base fee 3×5000), zero-tip omits the `expense:jito_tip` posting, ATA rent opening/refund both balance, and a Token-2022 ceiling/cap sweep against on-chain `get_transfer_fee` semantics (A6).
- **Tests (`arb-tx`)**: exact base fee for 3 required signers and for a secp256k1 precompile carrying 3 embedded signatures (payer + 3 → 20 000 lamports).
- **Tests (`arb-kamino-klend`)**: A7 loan-fee parity — exact origination fee (round-half-away, min 1 unit) exceeds the sizing estimate `amount × sf / 2^60` by at most 1 unit across a rate/amount sweep.
- **Docs**: `docs/ARCHITECTURE.md` §3.3 now documents the implemented settlement semantics (zero-sum identity, fees-only failures, ATA rent, Token-2022 ceiling, loan-fee parity); `API_DOCS.md` error-code catalog re-verified against `arb-errors` enums.

### Changed — 2026-12-06 (Phase 0 signer hardening, T0.3 partial)
- **Security**: Removed the `ALLOW_FILE_KEYPAIR_MAINNET` escape hatch — `SIGNER_BACKEND=file` is now rejected outright in mainnet-beta live `production` mode. Disk keypairs remain available for devnet/local runs only. `file` → `env` migration guidance updated in `.env.example` and `docs/security/branch-protection-and-secrets.md`.
- Added T0.10 to `docs/TASKS.md`: external KMS/HSM signer backend (`SIGNER_BACKEND=kms`), pending the OD decision on provider selection.

### Fixed — 2026-12-06 (CI supply-chain audit)
- **CI**: Added `checks: write` permission to the `supply-chain-audit` job in `.github/workflows/rust.yml` — `rustsec/audit-check` was failing with `Resource not accessible by integration` when creating its check run.
- **Supply-chain**: 12 `cargo-audit` vulnerabilities are all in transitive dependencies of `solana-sdk`/`solana-client` 2.3 (curve25519-dalek 3.2.0/4.1.3, ed25519-dalek 1.0.1, rustls 0.21.12, rustls-webpki 0.101.7, webpki-roots 0.24/0.25). `cargo update` to the latest 2.3.x confirmed no patched version exists within semver. Added documented, task-linked ignores in `.cargo/audit.toml` + `deny.toml` (rationale: AVX-512 backend not enabled, workspace's own clients already on patched versions) and tracked the real fix as **T0.9** — migration to the versioned solana split crates — in `docs/TASKS.md`.

### Added & Verified — 2026-12-06 (Institutional hardening + Devnet end-to-end proof)
- **Security & CI**: Removed `.github/workflows/antigravity-agent.yml`; hardened `.github/workflows/rust.yml` and `devnet-smoke.yml` (`contents: read`, `gitleaks`, `cargo-audit`, `cargo-deny`); added `deny.toml`, `.gitleaks.toml`, `.pre-commit-config.yaml`, `/secrets/` + `*_keypair.json` in `.gitignore`, `SignerPolicy`, `EnvKeypair`, and `KILL_SWITCH_FILE` / CLI kill-switch commands.
- **Config & Endpoint Isolation**: Completed strict env governance (`CONFIG_DUMP`, `CONFIG_STRICT`, `CONFIG_PROFILE`, `UNLIMITED_CAP`) in `crates/arb-config/src/{env.rs,validate.rs}`; isolated `Cluster::Devnet` endpoints (`DEVNET_RPC_HTTP_URL`, `DEVNET_WS_URL`, `SOLANA_DEVNET_RPC_URL`, `SHYFT_DEVNET_RPC_URL`) from mainnet env vars; updated `.env.example` completely.
- **Accounting, Oracle & Tx**: Added `crates/arb-strategy/src/costs.rs` (`PriceOracle`, freshness/confidence checks, Token-2022 ceiling fees, double-entry zero-sum verification), `PoolExposureLedger`, signature precompile fee accounting + `jitodontfront` in `arb-tx`, `ComputeUnitLimitMode::Measured` two-pass simulation in `arb-executor`, WAL-backed `SubmissionJournal` v4 & `RealizedPnlLedger` v2 in `apps/bot`, and simulation program-log error diagnostics in `apps/bot/src/transports.rs`.
- **Network & Continuity**: Added `PooledRpcTransport` (`crates/arb-provider/src/rpc_transport.rs`), `YellowstoneGrpcConfig` / `MultiSourceNormalizer` (`crates/arb-ingestion/src/yellowstone.rs`), explicit `FeedState` recovery (`Live`/`Degraded`/`Rebuilding`/`Halted`), parallel loop evaluation (`EVAL_PARALLELISM`), coherent evaluation refetch retry (`apps/bot/src/cycle.rs`), and bot-vs-scanner 100-case parity tests.
- **Documentation & On-Chain Proof**: Fixed BAMOS docs (`docs/16-boundary-aware-sizing.md`, `docs/reports/dalil.md`), added `docs/adr/0003-institutional-architecture.md`, `docs/runbooks/institutional-ops.md`, `docs/security/branch-protection-and-secrets.md`, and documented verified Devnet execution proof (`+2,958,935 lamports` realized net profit, tx `7Xj8vPGnBxoDw4DJaT1qqqhRFTs1r9wkVpmZ4w9wwDozs49ifmpJXpNHNBFP7CvzXa41ttpwhrmGg7wdajCyuNA`) in `docs/reports/DEVNET-EXECUTION-REPORT-2026-12-06.md`.

### Added — Phase 1 (Research & Plan)
- Canonical documentation OS under `docs/`:
  - `docs/PLAN.md` — master roadmap, phase ordering + gates, target crate layout.
  - `docs/REQUIREMENTS.md` — business analysis, roles, user stories, acceptance criteria (Given/When/Then), open decisions (OD-1..OD-7).
  - `docs/ARCHITECTURE.md` — C4 model (Context / Containers / Components) in Mermaid.
  - `docs/TASKS.md` — granular task tracker mapped to audit IDs (S/A/P/R/D/F/C/M/B).
  - `docs/DECISIONS.md` — ADR-0001..0011 with online-research justification.
  - `docs/API_DOCS.md` — interfaces, standardized result contract, config schema, error codes, metrics, logging contract.
  - `CHANGELOG.md` — this file.
- Research evidence recorded: Rust 2024 = 1.85.0 (Edition Guide); OWASP Secrets Management + Logging guidance.

### Added — 2026-12-06 (execution session: branch sync + Phase 1 + gates)
- Branch `main` synced to `origin/main` @ `f63c012` (5 commits: durable filesystem audit trail + rotating file logging, Knuth Algorithm D isqrt for U256, Raydium U256/U512 division perf).
- Merge conflicts in `apps/bot/src/bootstrap.rs` + `apps/bot/src/bot.rs` resolved by combining both sides (audit logger param + kill switch + discovered loops + discovery cache/eval parallelism).
- Canonical doc OS created/updated: `docs/PLAN.md`, `REQUIREMENTS.md`, `ARCHITECTURE.md`, `TASKS.md`, `DECISIONS.md`, `API_DOCS.md`, `CHANGELOG.md`; `README.md` doc map updated.
- Gates verified green: `cargo fmt --all -- --check` ✅, `cargo check --workspace --locked` ✅, `cargo test --workspace` ✅ (0 failures), `cargo clippy --workspace --all-targets -- -D warnings` ✅.
- Execution session continues: T1.3–T1.5 (accounting) verified implemented (double-entry journal + zero-sum; measured CU; expected-vs-actual deviation). Remaining: T1.6–T1.7, T2.x, T3.x, T4.x, T5.x, T6.x.

### Notes
- No new application source was written in Phase 1 (Plan-First Gate). Build-phase task execution has now started.
- No production/live infrastructure was touched (Destructive-Action Policy).
- `websearch` unavailable (HTTP 402); sources fetched directly. Re-verify volatile numerics (tips, CU) at implementation time.
