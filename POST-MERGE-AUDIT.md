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

## Open work — Phase D/E

- Persistent pending-submission journal and restart recovery.
- Bundle-to-transaction signature correlation.
- Finalized-only settlement and actual loan-token/native-SOL balance deltas.
- Realized PnL ledger with explicit handling of unrelated wallet activity.
- Differential SDK quote fixtures for every supported fee mode and direction.
- Full cargo fmt/check/clippy/test and long-running mainnet shadow soak.
