# TASKS — Granular Task Tracker

> **Status:** Phase 1 **complete & user-approved to proceed** (`"اكمل في تنفيذ كل المهام"`); build execution has started.
> **Latest verified state (2026-12-15, local only):** branch `fix/phase-zero-continuation-20261214`; `cargo fmt --all -- --check` ✅; `git diff --check` ✅; `arb-config` lib tests 38 passed; `bot` binary tests 53 passed; previous targeted `arb-strategy` lib tests 97 passed; `arb-executor` lib tests 40 passed / 1 benchmark ignored; targeted Clippy for bot/config/strategy/executor with `-D warnings` ✅. Solana Testnet RPC probe healthy; Jito Testnet `getTipAccounts` returned 8 accounts. Full workspace CI has not been rerun for this branch.
> Rule (DoD): a task is `[x]` only when tests pass 100%, logs are sanitized, and relevant `.md` files are synced. IDs map to `docs/audit/DISCOVERY_AUDIT.md` and `docs/archive/` historical audits.

## Phase 0 — Security & Halt (gate: S1/S2/S4 closed)
- [x] T0.1 (S1) Delete `.github/workflows/antigravity-agent.yml`; remove `curl|bash`, repo-write token, OAuth secret. → **verified** (staged deletion present).
- [ ] T0.2 (S1b) Rotate any exposed secret; log rotation; confirm old secret invalid. → **user action required** (rotation happens outside the repo; gitleaks CI is green).
- [ ] T0.3 (S2/S4/OD-5) Remove `load_keypair(path)` from prod path; add KMS/secret-manager signer fetch. → **partially done**: disk-file keypair is now rejected outright in mainnet-beta production (the `ALLOW_FILE_KEYPAIR_MAINNET` escape hatch removed; `file` backend survives only for devnet/local). External KMS/HSM signer backend still open — provider choice is an OD decision (T6.1).
- [ ] T0.10 (S2, depends on T6.1/OD) Add external signer backend (KMS/secret-manager or HSM) behind `SIGNER_BACKEND=kms` with provider selection documented in an ADR.
- [x] T0.4 (S3/S6) Ensure CI runs `gitleaks` + `cargo audit` + `cargo deny` (already partly present — verify green). → **verified** (rust.yml has all three jobs).
- [x] T0.5 (S5) Add test: live submit rejected unless mode∈{canary,production} ∧ ENABLE_LIVE_SUBMIT ∧ signer ∧ no kill switch. → **verified implemented** (`ExecutionPolicy::decide`, `validate.rs`, tests present).
- [x] T0.6 (F1–F5) Make caps explicit (`UNLIMITED`|value); validation rejects ambiguous `0`; add per-cap meaning test. → **verified implemented** (`UNLIMITED_CAP`, validate reject).
- [x] T0.7 (D4/C4) Change `max_slot_skew` default from `0` to 2–4; update `.env.example`. → **verified** (defaults now 2 / staleness 4).
- [ ] T0.8 Sync `.env.example`, `docs/security/`, `docs/runbooks/`, CHANGELOG.
- [ ] T0.9 (Supply-chain) Migrate off legacy `solana-sdk`/`solana-client` 2.3 onto versioned split crates (`solana-keypair`/`solana-message`/`solana-transaction` 3.x/4.x) to close the 10 RUSTSEC ignores in `.cargo/audit.toml` + `deny.toml` (curve25519-dalek 3.x/4.1.3, ed25519-dalek 1.0.1, rustls 0.21.12, rustls-webpki 0.101.7, webpki-roots 0.24/0.25 — no patches within semver). `cargo update` to latest 2.3.x verified no fix exists. CI job also needs `checks: write` for `rustsec/audit-check`.

## Phase 1 — Accounting (gate: 100% zero-residual; history immutable)
- [x] T1.1 (A1) Base fee = `num_signatures × 5000`; test 2-sig ⇒ 10000, +ed25519 precompile ⇒ 10000. → **verified** (`arb-tx::estimate_signature_fee` / `signature_fee` + precompile count).
- [x] T1.2 (A2/A3/R1) Persist valuation at send; settle uses stored value; test config-change ⇒ zero history change. → **verified** (`submission_journal.rs` persists/compares `raw_per_lamport`; settlement reads `pending.raw_per_lamport`).
- [x] T1.3 Introduce double-entry ledger (`hft-settle`); zero-residual identity test (priority not double-counted). → **verified** (`arb-strategy::costs::build_double_entry_journal` + `verify_double_entry_zero_sum`; persisted in bot ledger + residual kill-switch wiring).
- [x] T1.4 (A4) Measure/set `compute_unit_limit` from simulation. → **verified** (`ComputeUnitLimitMode::Measured`, `measured_cu_limit`, tuning/clamp paths).
- [x] T1.5 (A5) Auto compare estimate vs actual; surface drift. → **verified** (`hft_deviation_last_lamports` / `hft_deviation_cumulative_lamports` metrics + reconciliation expected-vs-actual path).
- [x] T1.6 Edge tests: failed tx = fees only; zero tip; multi-sig; new ATA; Token-2022 fee (A6); loan-fee parity (A7). → **verified** (`arb-strategy::costs` tests: failed-tx fees-only, zero-tip omission, ATA rent open/refund, Token-2022 ceiling/cap sweep; `arb-tx` tests: 3 required signers + secp256k1 precompile; `arb-kamino-klend` tests: sizing estimate ≤ exact origination fee, gap ≤ 1 unit across sf/amount sweep).
- [x] T1.7 Sync API_DOCS (error codes), ARCHITECTURE (settle), CHANGELOG. → **verified** (error-code catalog re-checked against `arb-errors` enums; ARCHITECTURE §3.3 gained implemented settlement semantics; CHANGELOG updated).

## Phase 2 — Fees & Valuation (gate: predicted≈actual; sourced valuation)
- [x] T2.1 Apply `EV(q)` scoring to 2-hop and multi-hop route/size ranking; net-profit floor and RiskGate remain the admission authority. → **verified** (2-hop EV retained; multi-hop route probe + loan sizing use fee-bucketed EV; quoted and post-modeled-cost net must both be positive; `arb-strategy` lib: 97 passed, `arb-executor` lib: 40 passed / 1 benchmark ignored; targeted Clippy all-targets with `-D warnings` passed).
- [x] T2.2 Tip from `getTipAccounts` (startup + periodic, configurable ~300s). → **implemented** (startup verification precedes the first execution cycle; periodic refresh remains in `poll_pending`).
- [ ] T2.3 Devnet cost reconciliation + landing-probability stability.
  - [x] Fix the protected Devnet smoke job: run one real Shadow engine cycle (`--once`), not the RPC-only `--probe-rpc`; assert Devnet + Shadow profile + signer disabled + live submit false + Jito bundles disabled; require the public `DEVNET_WALLET_PUBKEY` environment variable before bootstrapping.
  - [x] Add isolated Testnet RPC/WS/Jito endpoint configuration and a read-only `--probe-jito` (`getTipAccounts`) command; Testnet forcibly disables signer/live submission/bundles and DEX registry use. Config isolation: 38 tests; bot: 57 tests. Live read-only connectivity probe: Testnet RPC healthy; Jito returned 8 tip accounts.
  - [x] Persist the expected FeeLedger and simulated CU inputs with each submission; reconcile finalized v1 meta.fee against message.transactionConfig.priorityFee (derive base fee only when the v1 field exists), plus actual CU limit/consumption, costUnits, Jito tip transfers and ATA-rent deltas. Missing fee/CU fields remain unknown (None), never synthetic zero. Verified: bot 57 passed, arb-config 38 passed, arb-strategy 99 passed, arb-executor 41 passed / 1 benchmark ignored; Clippy all-targets for bot/config/strategy/executor/tx passed with -D warnings.
  - [x] Capture finalized wallet-wide token balance deltas grouped by mint + token program, including account creation/closure, and persist the observations in the realized transaction cost audit. These are actual balance movements, not inferred protocol fee attribution.
  - [ ] Collect repeated live C_predicted vs C_actual samples by transaction and fee component. Pool/protocol/loan/Token-2022 fee attribution still needs protocol-specific instruction/account decoders; expected FeeLedger entries are not actual observations. ATA-rent refunds and new-account rent must be measured independently. A Shadow simulation alone is not an actual-fee sample.
  - [ ] Measure Jito `p_land` by fee bucket on the published Jito Testnet endpoint; do not treat Testnet observations as Mainnet calibration. Devnet's published Jito endpoint is not available, so this leg is separate from the Devnet smoke.
- [x] T2.4 Sync docs, CHANGELOG. Updated EV code map, startup Jito verification, Devnet Shadow smoke correction, isolated Testnet diagnostics, and confirmed-transaction cost-audit instrumentation with explicit evidence boundaries.

## Phase 3 — Path Unification (gate: one sim/rpc; ≤800-line files; path-match 100%)
- [ ] T3.1 (P1) Collapse to one `simulate` (none outside tests).
- [ ] T3.2 (P2) All HTTP via `hft-rpc`; zero direct `ureq`/`RpcClient` elsewhere.
- [ ] T3.3 (P3) Split files > 800 lines (`main.rs`, `scan_multi.rs`, `engine.rs`).
- [ ] T3.4 Path-match test: 100 random cases bot vs scanner.
- [ ] T3.5 (OD-6) Fold scanner into `apps/hftd scan`.
- [ ] T3.6 Rename crates to `hft-*` (ADR-0003); update workspace `Cargo.toml`, README tree.
- [ ] T3.7 Sync ARCHITECTURE (target), README, CHANGELOG.

## Phase 4 — Data & Speed (gate: published timing + before/after)
- [ ] T4.1 (C1–C3) Pipeline self-recovery from backpressure/uncertainty; `has_current_snapshot` self-exit.
- [ ] T4.2 (B1/B18) Clock from stream; blockhash from slot-cache.
- [ ] T4.3 (B2) Cache discovery; invalidate on pool change.
- [ ] T4.4 (B3/B4) Reconcile + pending-poll on separate workers.
- [ ] T4.5 (B5/B6) Append-only WAL + batched fsync for journal & ledger.
- [ ] T4.6 (B7/B14) Shared connection agent per provider; tune probe timeout.
- [ ] T4.7 (B8) Bounded parallel loop eval.
- [ ] T4.8 Publish per-stage timing + ≥2-provider measured diff; document before/after.
- [ ] T4.9 Sync docs, CHANGELOG.

## Phase 5 — Submission & Continuity (gate: zero duplicate sends under chaos)
- [ ] T5.1 Journal state machine + restart-resume.
- [ ] T5.2 Chaos test (random disconnect) ⇒ zero duplicate sends; cover all states.
- [ ] T5.3 (C10) `MIN_BLOCKHASH_MARGIN`; provider cooldown/failover verification.
- [ ] T5.4 Sync docs, CHANGELOG.

## Phase 6 — Risk & Governance (gate: 2-week shadow; written go/no-go)
- [ ] T6.1 Resolve OD-1..OD-7 with user.
- [ ] T6.2 ≥2-week shadow run, zero residual evidence pack.
- [ ] T6.3 Canary plan + written financial-officer approval gate.
- [ ] T6.4 Sync reports, CHANGELOG.

## Continuous (7–8) — Observability & Security
- [ ] T7.1 Dashboards + alerts (settlement residual, drift, duplicate sends, provider recovery).
- [ ] T7.2 Keep `gitleaks`/`audit`/`deny`/fmt/clippy/test green each change.

## Doc OS bootstrap (this Phase 1)
- [x] TD.1 Create `docs/PLAN.md`, `docs/REQUIREMENTS.md`, `docs/ARCHITECTURE.md` (C4), `docs/TASKS.md`, `docs/DECISIONS.md`, `docs/API_DOCS.md`.
- [x] TD.2 Append `CHANGELOG.md`; update `README.md` doc map.
- [x] TD.3 User approval of Phase 1 (gate to start Phase 0 build) — approved via "اكمل في تنفيذ كل المهام".
