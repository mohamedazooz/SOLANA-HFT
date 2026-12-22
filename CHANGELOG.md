# Changelog

All notable changes to this project are documented here. Format: Keep a Changelog; versioning: SemVer. Newest first.

## [Unreleased]

### Changed — 2026-12-22 (PR #121 unified HFT audit & main merge hardening)

- **Main merge & protocol parity:** cleanly merged `origin/main` (`ecd9922`, including #133 live Clock sysvar alignment, `AccountStore` uncertainty retention, Pump `FeeConfig` live state, DLMM `consumed_input == requested_input`, Raydium CLMM legacy seed index & dynamic fee parity, Orca license removal, and bounded Devnet smoke `SCAN_MAX_ROUTE_CANDIDATES=50`).
- **Closed-loop fail-closed protocol fixes (`#122`):** `arb-damm-v2::fees_on_input` returns `ArbResult<bool>` failing closed on unknown `collect_fee_mode`; `arb-kamino-klend::flash_loan_terms` checks `get_extension_types()` before decoding `TransferFeeConfig` with unit test `kamino_undecodable_token_2022_transfer_fee_config_fails_closed`; `arb-raydium::transfer_fee` regression-tests truncated `TransferFeeConfig` TLV rejection.
- **Hotpath scanner hardening (`#123` + audit):** removed synchronous HTTP `getRecentPrioritizationFees` polling from `apps/bot/src/scanner/scan_multi/pricing.rs` (`PriorityFeeQuote` uses configured override or conservative CU-price cap); removed stale production `RouteDependencyCache` while retaining O(1) `VecDeque` FIFO eviction tests; preserved `SharedRpcClientCache` O(1) `VecDeque` eviction, stable `rejection_code`, and `discovery_funnel` metrics.
- **Cycle & reconciliation resilience (`apps/bot/src/cycle.rs`, `apps/bot/src/pending.rs`):** aligned multi-hop `is_fatal_state_error` handling with 2-leg recovery (`mark_uncertain_external` + `Ok(true)` snapshot rebuild instead of latching `kill_switch` on transient state gaps); restored dirty-loop marking on batch ATA check failure and `reconcile_once` rebuild; skipped empty `tracked_keys` reconciliation and guarded `set_live_feed_active` on feed health; avoided double-incrementing `multi_hop_cycle_count` on HTTP hydration retry.

### Changed — 2026-12-21 (scanner reliability: FIFO cache eviction, stable rejection codes, discovery funnel fields)

- **Route dependency cache (`apps/bot/src/scanner/scan_multi/evaluation.rs`):** replaced the O(n) LRU victim scan with O(1) FIFO eviction; insertion order is tracked explicitly in a `VecDeque` (a `HashMap`'s iteration order is not insertion order). Cache hits (existing key update) do not reorder entries. Regression tests `fifo_eviction_uses_explicit_insertion_order_not_hash_iteration` and `updating_an_existing_key_does_not_duplicate_fifo_nodes`.
- **Shared RPC client cache (`apps/bot/src/scanner/scan_multi/snapshot.rs`):** the bounded cache now evicts the oldest entry (one entry) instead of clearing the whole cache; existing reuse tests remain.
- **Stable rejection codes:** `quote_rejected` evaluations keep the verbose `reason` and add a `rejection_code` (`token_transfer_hook`, `token_transfer_fee`, `flash_loan_disabled`, `unsupported_fee_model`, `marginal_spread`, `inactive_pool`, `stale_or_incoherent_state`, `insufficient_liquidity`, or `unclassified`). Report classification prefers `rejection_code`.
- **Discovery funnel:** `discovery_funnel_counts` now reports `discovered`, `schedulable`, `hydrated` (null until a dedicated counter exists), `queued`, `in_flight`, `evaluated`, `quoted`, `cost_complete`, `positive`, `rejected`, `deferred` alongside the existing status counts.
- **Loop sizing bounds (`crates/arb-executor/src/loop_eval.rs`, `engine.rs`):** sizing bounds now resolve the oracle quote first and pass `raw_per_lamport` into `resolve_sizing_bounds`; multi-hop sizing bounds require the fresh loan-mint valuation.
- **Hourly loss limit (`crates/arb-strategy/src/risk.rs`, `crates/arb-errors/src/lib.rs`):** `RiskLimits` gains `max_hourly_loss_lamports` with a rolling trailing-hour net-loss window (`HOURLY_LOSS_WINDOW_MS`), and `RiskRejection::HourlyLossLimit` was added.
- **Cross-mint notional ceiling (`crates/arb-config`, `crates/arb-executor`, `apps/bot/src/scanner/scan_multi`):** `MAX_NOTIONAL_LAMPORTS` is converted to each loan mint's raw units with the fresh `raw_per_lamport` ratio and floor rounding. The effective borrow bound is the minimum of this value, the mint-specific raw cap, and live Kamino liquidity. A missing valuation rejects finite normalized caps; live Mainnet config requires a finite normalized cap.
- **Risk-ledger clock/recovery hardening (`crates/arb-strategy/src/risk.rs`, `apps/bot/src/bootstrap.rs`):** daily loss cannot be reset by a backwards UTC clock transition; rolling PnL/trade pruning handles non-monotonic record arrival; day-loss, hourly-loss and trade-rate checks share one lock snapshot. Bootstrap anchors restoration to the newer of local time and the latest finalized settlement so a clock rollback across midnight does not discard the active day's PnL.
- **Runtime configuration and read-only Mainnet scanner:** aligned `.env.example` with the normalized 8-SOL cap, 10,000-lamport net floor, daily/hourly stops and route budgets. The PowerShell scanner imports the local dotenv file without printing values and refuses non-Mainnet or live-capable configuration.

### Changed — 2026-12-21 (route venue wiring: Pump)

- **Scanner route graph venue wiring:** `build_global_candidates` maps `"Pump"` → `PoolMechanism::ConstantProduct`, and `intern_dex` / `intern_inventory_dex` preserve `"Pump"` instead of collapsing it to `"Unknown"`. (Orca remains disabled pending written license permission.)


### Changed — 2026-12-21 (Full-cycle net sizing, mainnet rescan, merge hardening)
- **Multi-hop sizing:** `optimize_multi_hop_loan_amount_scored` uses the adaptive exact-quote budget (up to 512 points) when `max_candidates == 0` and a neighbor climb after golden-section refinement so the selected loan is the integer full-cycle net peak. Regression test `two_pool_sizing_maximizes_cycle_net_not_first_swap_output` covers the first-swap-output versus full-cycle-net distinction.
- **Mainnet measurement:** read-only segment, focused CU probe, and non-DAMM scanner rescan after the sizing fix found no positive two-pool route (best net `-292` raw, negative even before modeled costs); no transaction was signed or submitted. See `docs/reports/MAINNET-CYCLE-NET-RESCAN-2026-12-21.md`.
- **Discovery cluster scope:** inventory snapshots now carry `coverage.cluster`; bot bootstrap, scanner export, and tests reject cross-cluster inventory files (merged from `origin/main` #114).
- **Math hardening:** `arb_math::U512` sqrt midpoint uses checked `div_ceil_2` instead of panicking on overflow.

> Production principal selection uses the analytical curve solver described below. Older Bellman/grid-search entries further down the changelog document the former implementation and remain for historical context.

### Added / Changed — 2026-12-16 (Cycle optimization, live Telegram prices, ADR-0005/0006 & VPS CI/CD)
- **Hot-path cycle optimization (`apps/bot/src/cycle.rs`)**: Consolidated `/prices` dashboard refreshes from four calls per cycle down to a single slot-cached refresh after execution and multi-hop stages; removed redundant `quote_exact_in` probes from rejected loops; added zero/non-finite divisor and pool-pair consistency guards in `compute_loop_prices` / `live_loop_market_context`; extracted shared alert and saturating metric helpers.
- **Telegram live market context & Arabic explanations (`apps/bot/src/telegram_format.rs`, `apps/bot/src/telegram.rs`)**: Added `/prices`, live pool price & spread formatting with mint decimals, zero-borrow formatting fixes so rejected opportunities never render `0.000000` misleadingly, and interactive dashboard controls.
- **Consensus-clock oracle & bounded exact principal sizing (`docs/adr/0005-consensus-clock-kamino-reserve-valuation.md`, `docs/adr/0006-bounded-exact-quote-principal-sizing.md`)**: Selected the freshest consensus-time Kamino reserve valuation and bounded exact-quote principal sizing across DEX/strategy/executor crates.
- **Deployment & Hygiene (`.github/workflows/deploy-vps.yml`, `crates/arb-raydium`, `apps/bot/src/scanner/scan_multi/cu_probe.rs`)**: Enabled automatic `main` deployment gated by `VPS_DEPLOY_ENABLED == 'true'`, cleaned up Clippy strict lints, and synced `docs/10-bot-operations.md`.

- Replaced production two-pool and multi-hop loan-amount candidate searches with piecewise analytical curve composition and a direct derivative solve. Added exact rational arithmetic, explicit CLMM/DLMM segment boundaries, Kamino liquidity/fee constraints, and bounded Jito profit-share regimes. Unsupported or insufficiently hydrated pool models fail closed; the selected size is quoted once and remains subject to final fee, risk, and simulation gates. See docs/12-analytical-dynamic-loan-sizing.md.
- **All route selection and CU diagnostics:** route ranking and the read-only cu_probe now use the same closed-form analytical solver and one exact selected-size quote per route. Production code no longer calls the bounded amount-grid optimizer; the old API remains compatibility/test-only.

### Fixed — 2026-12-15 (measured-CU priority fee preflight)
- **Two-pool and multi-hop execution:** in `Measured` CU mode, do not charge the configured 1.4M-CU ceiling fee during initial sizing and reject an otherwise viable route before measurement. The bounded preflight uses base fee + modeled tip, measures the composed route, and derives the final absolute V1 priority fee from the measured CU limit and retained route-scoped RPC samples.
- **Final admission:** reprice the external-fee ledger, re-check the configured net-profit floor and risk gate, recompute closing min-out floors, then rebuild and simulate the exact final-fee message whenever the priority fee changes. No signer/submission path is reached on a failed final gate. `Fixed` CU mode retains its fee-before-composition behavior.
- **Regression coverage:** 2.8M-lamport ceiling versus 790k-lamport measured fee at 395k CU; zero/empty sample distinction; multi-hop fee-ledger idempotence.

### Added - 2026-12-15 (confirmed transaction cost audit)
- **V1-only transaction path:** removed the Legacy/V0/ALT transaction builder, selector and fallback API; `arb-tx` now exposes only the V1 sealer. Jito dispatch and finalized reconciliation reject non-V1 envelopes/metadata, and the compatibility workflow tests V1 limits and rejection behavior only.
- **Expected-cost snapshot:** persist the per-component FeeLedger, CU limit,
  and simulation CU observation with the pre-dispatch journal entry; these
  survive WAL replay/restart.
- **Finalized actuals:** reconcile v1 transaction base/priority fee, CU limit,
  consumed CU, costUnits, configured Jito transfers, and ATA-rent movement;
  persist per-component deviations alongside realized PnL.
- **Wallet-wide token deltas:** reconcile actual pre/post token balances across
  every wallet-owned token account, grouped by mint and token program. Account
  creation/closure is represented as a zero-to-balance or balance-to-zero
  movement, and the evidence is persisted with the realized cost audit.
  This records observed asset movements; it does not guess protocol fee shares.
- **Validation:** the focused reconciliation + ledger source harness passes 13/13 tests; `cargo fmt` and `git diff --check` pass. The full `bot` crate suite has not yet been rerun after the latest V1 fixture corrections; CI is the integration gate.
- **Unknown stays unknown:** V1 RPC responses without an explicit
  measurement retain None; the audit does not infer a zero priority fee or
  zero CU usage. `simulateTransaction` rejects missing `unitsConsumed`.
- **Evidence:** bot 57 tests, config 38, strategy 99, executor 41 (one manual
  benchmark ignored); targeted all-target Clippy passed with -D warnings.
  This verifies the instrumentation, not repeated live fee reconciliation.
- **Remaining:** protocol-specific actual pool/protocol/loan/Token-2022 fee
  decoding, repeated confirmed-transaction samples, and Testnet Jito landing
  probability remain open under T2.3.


### Added — 2026-12-15 (isolated Testnet diagnostics)
- **Cluster config:** added `Cluster::Testnet` with dedicated
  `TESTNET_RPC_HTTP_URL` / `TESTNET_WS_URL` endpoints and separate
  Testnet Jito Block Engine URL/fallback variables. Mainnet RPC, WS, signer,
  and Jito environment values are ignored on Testnet.
- **Read-only guard:** Testnet config is forced to ReadOnly with signer,
  live-submit, Jito bundles, DBI credentials, and wallet key material
  disabled; config validation rejects programmatic attempts to enable them.
- **Jito probe:** added `--probe-jito`, restricted to Testnet, which calls
  only `getTipAccounts` and exits before inventory/bootstrap. Testnet DEX
  adapter construction fails closed until program deployments are verified.
- **Tests:** Testnet isolation and policy tests pass (`arb-config` 38 tests;
  `bot` 53 tests); targeted Clippy across bot/config/strategy/executor passes
  with `-D warnings`.
- **Connectivity:** live read-only probe confirmed Testnet `getEpochInfo`
  health and Jito `getTipAccounts` returned 8 accounts. No bundle or
  transaction was signed/submitted; this does not measure landing probability.

### Fixed — 2026-12-15 (Devnet Shadow smoke runs the engine)
- **Workflow:** replaced the RPC-only `--probe-rpc` command with a single
  `--once` Shadow engine cycle in the protected `devnet` environment.
- **Safety gates:** the job pins `SOLANA_CLUSTER=devnet`,
  `APP_MODE=shadow` + `CONFIG_PROFILE=shadow`, disables the signer,
  live submission, and Jito bundles, and fails closed if the public
  `DEVNET_WALLET_PUBKEY` environment variable is missing.
- **Evidence boundary:** this is a read-only Shadow simulation, not a
  confirmed-transaction fee sample. T2.3 remains open for repeated
  per-component predicted-vs-actual reconciliation and separate Jito
  Testnet landing-probability observations.

### Added — 2026-12-14 (multi-hop EV scoring and startup Jito verification)
- **Multi-hop sizing:** added a scored sizing API that ranks candidates by
  fee-bucketed expected value (EV), with net profit as the tie-breaker. The
  tip-convergence wrapper passes the currently modeled tip into the scorer so
  dynamic-tip repricing does not subtract the same tip twice. Existing max-net
  APIs remain available for compatibility.
- **Multi-hop route selection:** route probes now include resolved priority
  fees and candidate dynamic Jito tips in the EV score. Positive net profit
  and the existing RiskGate remain the admission criteria; EV is ranking only.
- **Jito startup safety:** getTipAccounts allowlist verification now runs
  before the first execution cycle when bundles are enabled; the existing
  configurable periodic verification remains active.
- **Regression coverage:** added scored 3-hop sizing tests for EV-aware loan
  sizing, strict post-tip profitability, and single-subtraction of the modeled
  tip during convergence. Local validation: `arb-strategy` lib 97 passed;
  `arb-executor` lib 40 passed / 1 benchmark ignored; targeted Clippy passed
  with `-D warnings`.

### Fixed — 2026-12-14 (multi-hop dynamic tip now re-sizes the loan, fail-closed)
- **Engine (`run_once_multi_hop`):** the loan amount was previously sized with
  tip-free costs and only re-evaluated at the same amount after the Jito tip
  was priced, so the submitted size was optimal for costs the auction would
  not charge. New `arb_strategy::graph::converge_multi_hop_tip_with_sizing`
  re-sizes under tip-inclusive costs until the tip implied by the plan's gross
  profit equals the modeled tip (bounded passes, non-convergence fails closed,
  final plan re-evaluated under final costs). `CycleReport` still carries the
  last sizing pass's `candidates_evaluated`/`candidates_infeasible`.
- **Tests:** mock-adapter unit tests (unit scope only; live execution keeps
  real adapters and on-chain accounts): tip-consistency invariants on the
  profitable 1.21x triangle and fail-closed rejection of an oscillating tip
  policy. Workspace: 626 passed, 0 failed.

### Added — 2026-12-14 (multi-hop scanner simulation closes the L-001 gap)
- **Simulation (`scan_multi::simulation`):** New `simulate_multi_hop_plan`
  composes and seals the exact N-hop (3..=6) transaction the live engine's
  multi-hop stage submits: engine-identical per-hop min-out floors
  (`TxExecutionLimits::multi_hop_min_outputs`), intermediate ATAs, V1 sealing,
  and the same pooled-RPC `simulateTransaction` transport as 2-hop sims.
- **Prerequisites:** `ensure_multi_hop_simulation_prerequisites` derives and
  verifies payer + loan ATA + every intermediate ATA (canonical ATA PDA,
  engine-identical derivation pinned by regression test); missing accounts
  fail closed with an explicit reason instead of a bogus RPC failure.
- **Account derivation:** `multi_hop_token_accounts` mirrors the engine's
  `build_multi_hop_accounts` (loan ATA + one ATA per non-closing hop output
  mint, hop order preserved); tested against the canonical ATA PDA and for
  fail-closed missing-snapshot rejection (2 new tests; workspace 624 passed).
- **Status classification:** removed the stale
  `positive_quote_multi_hop_executor_not_ready` gate — >2-hop candidates now
  flow into real simulation exactly like 2-hop ones;
  `route_executable_by_current_composer` now reports the composer's actual
  2..=6-hop support.

### Fixed — 2026-12-14 (Phase-Zero re-verification session)
- **Fixed:** Garbled interior-whitespace run in the
  `SCAN_JITO_TIP_LAMPORTS` + `JITO_BUNDLE_ENABLED=false` rejection message
  (`apps/bot/src/scanner/scan_multi/pricing.rs`); logic unchanged, existing
  Jito policy tests cover the path.
- **Docs:** Regenerated the Phase-Zero deliverable set as verified evidence:
  `ENGINEERING_BASELINE.md` (git/toolchain/test baseline: 622 tests green,
  fmt/clippy clean), `MODULE_INVENTORY.md` (crate ownership + dependency
  direction), `KNOWN_ISSUES.md` (fresh audit findings F-001 and verified-clean
  list for the direct-to-main commits `9dc6ceb`/`7cc611d`),
  `EXECUTION_PATH.md` (canonical engine + scanner pipelines),
  `PERFORMANCE_BASELINE.md` (measured vs inherited vs unmeasured).

### Fixed — 2026-12-12 (multi-DEX opportunity coverage and sizing)
- **Candidate selection:** Replace lexicographic-prefix exact quoting with round-robin directional DEX-pair selection and bottleneck-liquidity prioritization; reports explicitly state this is not a marginal-spread or profitability score.
- **Loan bounds:** Apply configured MIN_LOAN_AMOUNT from the environment or CONFIG_PATH to scanner sizing and CU probes; reject values below Kamino's two-raw-unit floor or above current reserve liquidity.
- **Inventory coverage:** Default the bootstrap to full pagination and persist per-source page counts/completeness for DLMM, DAMM v2, and Raydium; bounded or unavailable sources are visible as incomplete.
- **Bellman sizing:** Evaluate the full candidate union when it fits the budget; otherwise retain stratified depth-boundary neighbours and sample the remaining candidate domain. Preserve the bounded 128-input/128-state defaults to avoid increasing scanner latency without measurement.
- **Tests:** Add exact-route fairness, bottleneck-liquidity ranking, configured minimum-loan, and Bellman candidate-budget regression coverage.

### Fixed ? 2026-12-12 (multi-DEX scanner live cost and latency)
- **WebSocket evidence:** Classify actual account notifications into pool state, SPL/Token-2022 vault, Meteora BinArray, Raydium CLMM TickArray, and other dependencies; report both notification totals and unique updated accounts.
- **Priority fee:** Estimate a route fee from getRecentPrioritizationFees, percentile and compute-unit limit, with a capped configured CU-price fallback and a short cache for provider failures.
- **Jito:** Use the configured bundle-enabled/profit-share policy, enforce the bundle tip floor/cap, and re-run Bellman sizing until the modeled dynamic tip converges or the candidate remains incomplete.
- **Valuation:** Test SOL-to-USDC raw-unit scaling and allow a conservative route-WSOL valuation fallback when Kamino reserve prices are stale and WSOL is the route bridge.
- **Latency:** Reuse the first coherent snapshot when the final dependency closure is unchanged; add Bellman candidate/state budgets and fair round-robin dirty-route scheduling.
- **Tests:** Add account-role classification and six-decimal USDC valuation regression coverage.


### Fixed — 2026-12-12 (multi-DEX scanner slot provenance)
- **Scanner telemetry:** Separate coherent HTTP quote snapshot slots from last observed per-pool WebSocket update slots. Missing WebSocket updates remain `null`/`unknown` instead of being reported as a slot mismatch; disconnects clear pre-gap pool update slots.
- **Subscription coverage:** Report acknowledged per-route dependency subscription coverage separately from actual pool account notifications, keep dependency closures current after quote reevaluation, and count subscriptions added during inventory rescan.
- **Observability:** Split WebSocket notifications into Clock, pool state, vault, DLMM BinArray, Raydium TickArray and other dependencies so Clock heartbeats cannot be misread as pool updates.
- **Tests:** Cover unknown, matching, and differing WebSocket pool-slot comparisons, and verify Clock notifications are classified separately.
- **Devnet smoke:** The Windows PowerShell smoke script now enables the existing vendored-OpenSSL feature automatically on Windows; Linux invocation remains unchanged.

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
