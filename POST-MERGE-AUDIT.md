# Post-Merge Audit — AMM Classification and Optimizer Regression

Base commit: `513808532e18711bc6728b2f4f95e19cafb3d4dc` (PR #12 merge).

## Findings addressed in this patch

1. `PoolMechanism::ConcentratedTick` was also used for Meteora DAMM v2
   non-compounding pools. That classification conflated a single bounded
   sqrt-price range with Raydium's initialized tick-array model. Added
   `ConcentratedRange` and classified DAMM v2 non-compounding modes with it.
2. Optimizer finite-depth handling now recognizes `ConcentratedRange` as a
   finite range-bound curve, while keeping it distinct from tick arrays.
3. `optimizer_sizes_within_pool_depth` encoded the pre-Phase-ABC assumption
   that leg-B depth could be converted into a hard loan cap using leg-A's
   marginal rate. That contradicts the Phase-ABC implementation contract.
   Replaced it with a regression asserting the leg-A-only hard cap and exact
   leg-B input feasibility through the two exact adapter quotes.
4. Added `docs/17-amm-models-and-fee-accounting.md` documenting separate curve
   shapes and protocol-specific fee pipelines for DLMM, Raydium CPMM, Raydium
   CLMM and Meteora DAMM v2.

## Validation status

- Source archive is the Phase-ABC artifact already merged by PR #12.
- Static source review and textual consistency checks performed.
- `git diff --check` and TOML parsing are run during packaging.
- Rust compile/test validation is **not available in this environment**:
  `cargo` and `rustc` are not installed. No claim of compile-verified status.
- `ARB_LIVE=0` and `DRY_RUN=true` remain mandatory.

## Phase D implementation status

The durable pre-dispatch signature journal, Jito bundle correlation, finalized `getTransaction` retrieval, loan-ATA balance reconciliation, actual fee/tip attribution, wallet SOL movement identity, and signature-keyed realized-PnL ledger have been implemented in the follow-up revision. See `docs/19-finalized-transaction-reconciliation.md` for exact invariants.

## Remaining Phase D/E gates

- Freshness-bounded dynamic valuation for non-WSOL loan assets; the current `raw_per_lamport` remains config-supplied.
- Token-2022 withheld-fee extension differential fixtures and explicit supported-mint policy.
- Differential SDK quote fixtures for every supported fee mode and direction.
- Full `cargo fmt/check/clippy/test` on Rust 1.82+ and pinned dependencies.
- 24-hour mainnet shadow soak; no live broadcast during this gate.


## Phase E implementation status

The first hot-path optimization increment is in `PHASE-E-IMPLEMENTATION-REPORT.md`:
- The sizing optimizer returns its cached winning `ArbPlan` rather than
  performing a duplicate final quote.
- Dynamic tip changes reprice external costs without re-running both DEX quotes.
- Optimizer wall-time telemetry and candidate counts are emitted in cycle logs.

These are source changes, not measured speedup claims. Release-mode Criterion
benchmarks, flamegraphs, and 24-hour shadow validation remain outstanding.


## Phase F BinArray and VPS handoff status

Phase F source changes and deployment assets are documented in `PHASE-F-IMPLEMENTATION-REPORT.md`, `docs/21-meteora-bin-array-engineering.md`, and `HANDOFF.md`. The adapter now validates BinArray parent pool, signed index/PDA correspondence, snapshot key and duplicate index; validates bitmap-extension parent/key; passes the configured `risk.max_bin_arrays_per_swap` to the official SDK selection helper; and traverses depth with a bounded current-array cursor. Added fixture coverage includes negative signed array-index semantics, cross-array Y->X traversal, wrong parent pool and wrong PDA/index.

VPS deployment assets target Ubuntu 24.04 and keep the service in shadow mode. Static checks (Bash syntax, JSON/TOML parsing and diff whitespace checks) pass. Rust formatting, compilation, Clippy and tests have **not** been run in this container because `cargo`, `rustc` and `rustfmt` are unavailable. The VPS build script is a mandatory acceptance gate; Phase F is not compile-verified.
