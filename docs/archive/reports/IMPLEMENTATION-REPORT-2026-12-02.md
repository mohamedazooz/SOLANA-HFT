# SOLANA-HFT — Implementation Report

**Date:** 2026-12-02
**Base:** `origin/main` at `32e8be9521d9a7d343d4e48ed5393f02cdeecea6`
**Implementation branch:** `fix/comprehensive-hft-hardening-2026-12-02`
**Worktree:** `C:\Users\azoozz\Projects\SOLANA-HFT-IMPLEMENTATION`

## Summary

A clean worktree was created from the freshly fetched `origin/main`. The original local worktree and its branch were not modified. Changes are local and uncommitted; no commit, push, PR, transaction submission or deployment was performed.

The implementation focuses on candidate ranking correctness, actual landing-probability integration, WebSocket event batching, configuration that previously had no effect, regression tests and documentation. The existing live-submission block and independent risk admission path were preserved.

## Changes made

### 1. Correct signed expected-value rounding

File: `crates/arb-strategy/src/evaluation.rs`

- Negative values now use `-ceil(abs(net) × probability)`, which is mathematical floor for a negative value.
- Positive values continue to use floor.
- Probability denominators of zero and probabilities outside `[0,1]` are rejected.
- The full signed range, including `i128::MIN`, is handled.
- Regression assertions cover `-100 × 2/3 = -67`, `i128::MIN`, zero probability and malformed probabilities.

### 2. Scored loan-size optimizer

File: `crates/arb-strategy/src/optimizer.rs`

- Added `optimize_loan_amount_scored`, which accepts a deterministic lexicographic scoring callback.
- The new Engine path ranks candidates by expected value first and conservative net profit second.
- The legacy `optimize_loan_amount` API remains available and keeps its original max-net-profit objective.
- Added unit and integration test cases for custom scoring and tie-breaking. The integration test is present but could not be run locally because its SDK dev-dependency graph reaches the OpenSSL blocker described below.

### 3. Landing-aware candidate scoring

File: `crates/arb-executor/src/engine.rs`

- Engine now accepts a shared `LandingTracker`.
- Every feasible loan-size candidate is scored using its own dynamic Jito tip, conservative conversion of that tip into loan-mint raw units, and the fee-bucketed measured landing probability.
- The fee bucket uses priority fee + tip, matching the bid field already stored in the submission journal and recorded by `LandingTracker`.
- Before the tracker has enough samples, the Engine uses the configurable cold-start prior.
- The winning candidate is repriced with the same tip before risk admission and final min-out construction.
- EV remains a ranking objective only. It does not replace or bypass `RiskGate` / `RiskLedger`.

### 4. Conservative landing prior

File: `crates/arb-config/src/lib.rs`

- Added `StrategyConfig.landing_prior_bps`, defaulting to 2,500 bps (25%).
- Added validation for the probability range 0..=10,000 bps.
- The prior is an explicitly configurable bootstrap assumption, not a measured result.

### 5. Meteora BinArray setting is now effective

Files: `crates/arb-config/src/lib.rs`, `apps/bot/src/main.rs`

- The existing `MeteoraConfig.quote_bin_arrays_take` setting is now passed into `MeteoraDlmmAdapter`.
- Config validation requires the take count to be positive and no greater than `risk.max_bin_arrays_per_swap`.
- Added tests for valid and invalid configurations.

### 6. Bounded WebSocket event batches

Files: `crates/arb-ingestion/src/data_feed.rs`, `apps/bot/src/main.rs`

- Added `FeedEvent::AccountBatch`.
- Added `next_events(timeout, max_events)`, which waits for one event then drains up to a bounded number of queued events.
- Consecutive account events are grouped without dropping or reordering any account update.
- Slot heartbeats are coalesced to the latest heartbeat within a segment.
- Connected/disconnected events are hard barriers and are not merged across.
- The bot drains at most 256 feed notifications per tick, applies all account updates in the batch, and performs at most one expensive Engine cycle for that batch.
- Feed health, per-account slot regression, uncertain-state and HTTP snapshot-rebuild protections remain in place.
- Added tests for account-order preservation and connection-transition barriers.

### 7. Documentation

- Added `docs/adr/0002-landing-aware-ranking-and-feed-batching.md`.
- Updated `docs/12-cross-dex-opportunity-evaluation.md` to match the implemented EV, cold-prior, measured-bid and optimizer semantics.
- Updated README reading order and production-operations description.

## Validation results

| Check | Result | Detail |
|---|---|---|
| `cargo fmt --all` | Passed | Workspace formatted |
| `cargo fmt --all -- --check` | Passed | No formatting diff |
| `git diff --check` | Passed | No whitespace errors |
| `cargo check --locked -p arb-strategy --lib` | Passed | Strategy library compiles with the new scored API and EV code |
| `cargo test --locked -p arb-math -p arb-config` | Passed | 36 tests total: 24 math and 12 config |
| `cargo check --locked -p arb-ingestion --lib` | Blocked | OpenSSL development installation missing on Windows |
| `cargo test --locked -p arb-strategy --lib` | Blocked | Test dev-dependencies pull Solana/SDK crates that build vendored OpenSSL |
| `cargo check --locked -p arb-executor --lib` | Blocked | Same OpenSSL/Perl environment failure |
| Full workspace check/tests | Not completed | Executor, ingestion and DEX integration targets remain unverified locally |

### Exact local build blocker

The Windows toolchain is `x86_64-pc-windows-msvc`. `openssl-sys v0.9.118` attempts to build vendored OpenSSL and invokes `perl ./Configure`, but the available Git-for-Windows Perl is unavailable to the build process / lacks the required Perl modules. A system OpenSSL runtime exists at `C:\Program Files\OpenSSL-Win64`, but it contains runtime DLLs only; OpenSSL headers and import libraries are absent. Thus the affected checks stop inside the dependency build script before compiling the target crate. This is an environment blocker, not proof that the edited Rust modules compile.

No OS packages or global toolchains were installed during this run.

## Remaining verification / release gates

1. Run all affected targets on a clean Linux CI runner with the locked toolchain and dependencies.
2. Run the `arb-ingestion` unit tests to verify the new `AccountBatch` coalescing code compiles and passes.
3. Run `arb-strategy` unit and integration tests, including the new custom scoring test.
4. Run `arb-executor` and `bot` checks; verify ownership/borrowing and Engine wiring that local OpenSSL currently prevents us from compiling.
5. Add/execute differential tests for Meteora DLMM, DAMM v2, Raydium CPMM/CLMM and Kamino instructions against the pinned SDKs / program behavior. No DEX pricing formula was changed in this implementation.
6. Validate non-WSOL loan-mint valuation freshness and confidence; Token-2022 transfer-fee/epoch behavior; unsupported extensions; actual transaction message fee and signature count.
7. Run controlled cluster simulations and fault-injection for WebSocket overflow/reconnect, account ordering and recovery snapshots.
8. Measure event-to-decision latency and queue depth before/after batching. No performance improvement is claimed until measured on the same host/provider.
9. The measured `LandingTracker` remains process-memory state and is not rehydrated across restart. This iteration wires the measurement into candidate ranking but does not yet persist EWMA state; after restart the configured cold prior is used until enough new finalized observations are collected.
10. Preserve the explicit live-submit gate. No live mainnet release should occur until the existing CI, non-WSOL valuation, Token-2022 differential tests and 24-hour shadow soak requirements are completed and independently reviewed.

## Safety and repository state

- `main` was not changed.
- Original local branch `feat/http-rpc-failover-provenance` was not changed.
- All implementation edits are on `fix/comprehensive-hft-hardening-2026-12-02` in the isolated worktree.
- No keypair was loaded, no transaction was signed or sent, and no wallet funds were touched.
- No commit, push, pull request or deployment was performed.
- Live submission remains blocked by the existing application release gate.
