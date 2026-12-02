# PR — Post-Merge AMM Model Separation and Optimizer Regression

## Base

`main` at `513808532e18711bc6728b2f4f95e19cafb3d4dc` (PR #12, Phase A/B/C already merged).

## Scope

- Add `PoolMechanism::ConcentratedRange` to distinguish Meteora DAMM v2's bounded sqrt-price range from Raydium CLMM's initialized tick-array model.
- Classify Meteora DAMM v2 non-compounding collect-fee modes as `ConcentratedRange`; retain compounding mode as `ConstantProduct`.
- Keep Raydium CLMM as `ConcentratedTick`, Raydium CPMM and DAMM v2 compounding as `ConstantProduct`, and Meteora DLMM as `SingleBinLadder`.
- Ensure optimizer treats `ConcentratedRange` as finite-range depth, but never uses it as a tick-array model.
- Replace the stale composition assertion that treated leg-B depth as a hard loan cap from leg-A's marginal price. The updated fixture raises flash-reserve liquidity so the test actually exercises the smaller leg-B DLMM bin boundary; the exact two-leg quote path must reject sizes beyond it.
- Add protocol-specific curve and fee accounting documentation and source register links.

## Explicit non-goals

- No new protocol fee implementation was copied across adapters.
- No changes to live execution policy; keep `ARB_LIVE=0` and `DRY_RUN=true`.
- Phase D persistence and finalized balance-based PnL are not implemented in this patch.

## Validation

- `git diff --check`: passed during packaging.
- 17 Cargo.toml files parsed with Python `tomllib`.
- Inventory paths and mechanism references checked statically.
- Rust compile, clippy, formatting and test execution are not claimed: this packaging environment has no `cargo` or `rustc` binary. Run the full CI gate before merging.
