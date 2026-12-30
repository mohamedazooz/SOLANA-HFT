# SOLANA-HFT — Current Main Branch Baseline

**Commit:** `6b64322082d26fb63bef8afc7a4b7141a67f1d23` (HEAD of `main` at `6b64322`)
**Commit Message:** `feat: mainnet shadow validation, module splits, ternary segment refinement`
**Date:** 2026-12-27
**Branch:** `main`
**Working Tree Status:** Clean (no uncommitted changes)

---

## Repository Architecture

This is a Rust workspace implementing atomic two-pool and multi-hop Solana arbitrage. The workspace contains 35 crates organized into 7 layers:

### Layer 0 — Primitives
- `arb-types`: Core value types (`SwapForY`, `TokenPair`, slot types, shared enums)
- `arb-errors`: Typed error catalog (`MathError`, `ArbError`, …)
- `arb-math`: Checked integer/fixed-point primitives (256-bit `mul_div_floor/ceil`, SF60 fixed point, KLend `Fraction`-exact rounding)

### Layer 1 — Configuration & Transport
- `arb-config`: Strict env governance (`Config` load/validate, cluster endpoint isolation, live-submit authorization gates)
- `arb-provider`: HTTP RPC transport + `PooledRpcTransport`, rate-limit handling

### Layer 2 — Market data & state
- `arb-ingestion`: WS accountSubscribe fan-out, Yellowstone gRPC config/normalizer, feed health state machine
- `arb-state`: `AccountStore` (write-versioned), snapshot coherence, `reconcile`

### Layer 3 — Protocol adapters (no I/O)
- `arb-protocol-interface`: `DexAdapter` trait, `DiscoveredKeys`, quote types, `DepthProfile`/`DepthBoundary`
- `arb-meteora-dlmm`: DLMM state decode, bin-array discovery, exact-in quote via official `commons` SDK primitives
- `arb-meteora-dlmm-pro`: DLMM Pro (tick-based) decode, tick-walk exact-in quotes with dynamic fees
- `arb-meteora-damm-v1`: DAMM v1 (legacy Dynamic AMM) decode, constant-product exact-in quotes
- `arb-meteora-damm-v2`: DAMM v2 (cp-amm) decode + exact quotes + instructions
- `arb-raydium`: CPMM (cp-swap) and CLMM (AMM v3) pure-math ports
- `arb-raydium-amm-v4`: Raydium AMM v4 (legacy 675kPX9) decode and quotes
- `arb-raydium-stable`: Raydium Stable AMM decode and quotes
- `arb-kamino-klend`: Reserve decode, `available_liquidity`, flash-loan fee SF-parity math, borrow/repay instructions
- `arb-pump`: PumpFun adapter

### Layer 4 — Decision
- `arb-strategy`: `RouteGraph` + `bellman_best_cycle` (memoized V(m,a) exact-quote search, depth-boundary-aware candidate sets, budgets), cost model, risk gate (`risk.rs`), tx limits, BAMOS single-bin sizing

### Layer 5 — Transaction & Execution
- `arb-tx`: Flash-loan arbitrage tx composition (borrow → swaps → repay), Transaction V1 (SIMD-0385) sealing via `solana-message-4`/`solana-transaction-4`
- `arb-executor`: Simulation-first executor: policy gating (Shadow vs live), `ComputeUnitLimitMode::Measured` two-pass CU, priority-fee estimation, landing windows, Jito bundle submission path, store-to-view cycle

### Layer 6 — Application
- `apps/bot`: Binary: engine loop (`cycle.rs` incremental dirty-loop evaluation, batch hydration, optional-key tracking), WAL `SubmissionJournal` v4, `RealizedPnlLedger` v2, Telegram notifications, kill switch, `scan_multi` scanner
- `apps/notifier`: Telegram reporter + interactive dashboard bot

---

## Test Results (Workspace `cargo test --workspace --all-features --locked`)

| Test Suite | Passed | Failed | Notes |
|---|---|---|---|
| `arb-tx` tests | 47 | 0 | V1 transaction sealing and composition |
| `arb-tx` compose tests | 12 | 0 | Multi-hop flash arb composition |
| `arb-tx` DLMM tests | 10 | 0 | Two-pool DLMM atomic composition |
| `arb-types` tests | 6 | 0 | Opportunity breakdown and fee ledger totals |
| `bot` unit tests | 134 | 0 | Lifecycle, ATA, cycle, env, journal |
| `generate_loops` tests | 3 | 0 | Skeleton config and route generation |
| `scan_multi` tests | 285 | 0 | Full scanner discovery, pricing, simulation |
| `ws_probe` tests | 3 | 0 | WebSocket endpoint list |
| `notifier` unit tests | 11 | 0 | Formats and Telegram events |
| **Total** | **498** | **0** | All tests pass |

*Clippy with `-D warnings`: 17 errors (pre-existing, mostly `clippy::type-complexity` in `discovery.rs` and `clippy::explicit_auto_deref` in `run/entry.rs`, plus dead-code warnings in `universe.rs`). These do not affect compilation or test suites.*

*Cargo fmt: Passes cleanly.*

---

## CI Status

| Workflow | Trigger | Status |
|---|---|---|
| `rust-ci.yml` | push/PR | Runs `cargo fmt`, `cargo clippy`, `cargo test --workspace`, `cargo audit`, security checks |
| `devnet-smoke.yml` | push/PR (paths-limited) | Devnet RPC + WS + Raydium SDK parity comparison; requires Devnet inventory artifact |
| `architecture-boundaries.yml` | push/PR | Enforces on-chain/off-chain dependency boundaries via `check_layer_boundaries.py` |
| `dlmm-quote-tests.yml` | — | DLMM quote differential tests |
| `pr-validation.yml` | PR | PR validation pipeline |
| `rust.yml` | — | Rust toolchain and MSRV checks |
| `security.yml` | — | Security audit (`cargo audit`) |
| `deploy-vps.yml` | — | VPS deployment script |

*All CI pipelines are configured to run on `ubuntu-24.04` with Rust 1.100.1 (CI) / 1.93.0 (MSRV). The workspace defaults to shadow mode (`APP_MODE::Shadow`) with `enable_live_submit=false` and `SignerBackend::Disabled`.*

---

## Open Issues (from `KNOWN_ISSUES.md`)

### P0 / Critical
- None currently open. All P0 findings from prior sessions have been resolved or carried as verified limitations.

### P1 / Core functionality
- **L-002 · Non-WSOL loan valuation:** Requires a Kamino reserve price within `MAX_PRICE_AGE_MS`, an explicit `LOAN_MINT_RAW_PER_LAMPORT[_MINT]` env ratio, or a WSOL-bridge route fallback. Otherwise the candidate is rejected with `UnknownFeeInput` — fail-closed, not a correctness bug.
- **L-003 · Measured hot-path p99 under production WS load:** Remains unmeasured in CI; unit tests verify histogram wiring only.

### P2 / Performance / Reliability
- **L-001 · Multi-hop execution surface:** 3..=6-hop live submission requires all intermediate ATAs to exist for the paying wallet; missing accounts fail closed at admission.

### P3 / Maintainability
- 17 clippy lints (type complexity, explicit auto-deref) across `apps/bot/src/`.
- Dead-code warnings for several utility functions in `apps/bot/src/universe.rs`.

---

## Known Limitations

1. **Non-WSOL loan valuation** (L-002): Requires external price oracle or WSOL-bridge fallback.
2. **Hot-path p99 latency**: Unmeasured under production WS load in CI.
3. **Multi-hop 3..=6 hops**: Requires all intermediate ATAs; fails closed if missing.
4. **Clippy warnings**: 17 pre-existing lints in `apps/bot/src/`.

---

## Security Configuration

- `Config::default` is fail-closed: `AppMode::Shadow`, `enable_live_submit=false`, `SignerBackend::Disabled`
- `MAINNET_LIVE_EXECUTION_DISABLED` hard-coded in both config validation and executor policy
- Live submission requires ALL of: `APP_MODE=production` (or canary), `ENABLE_LIVE_SUBMIT=true`, an enabled signer backend, and `I_UNDERSTAND_LIVE_TRADING=1`
- Legacy live aliases (`DRY_RUN=false`, `LIVE`, `EXECUTE_LIVE`, `SOLANA_LIVE_EXECUTION`, `ARB_LIVE`, `ARB_MODE=live`) are inert
- Shadow and read-only modes do not submit transactions
- `CONFIG_PROFILE=shadow` changes the mode to Shadow and sets `enable_live_submit=false`
- Provider quota manager with typed capability registry, integer milli-token buckets per provider+method
- Bounded backoff jitter, conservative assumption policy (effective 1 req/s for unknown hosts)

---

## Current Execution Mode

- **Default:** `AppMode::Shadow` with `enable_live_submit=false` and `SignerBackend::Disabled`
- **Mainnet cluster selection** only selects the cluster; it does **not** authorize transaction submission
- **Production live execution** is hard-disabled and requires explicit multi-gate authorization that cannot be satisfied without intentional configuration changes
- **All CI pipelines run in shadow / read-only mode** — no live transaction submission occurs
- **Devnet live submission** requires: `APP_MODE=production` (or canary), `ENABLE_LIVE_SUBMIT=true`, enabled signer backend, and `I_UNDERSTAND_LIVE_TRADING=1`

---