# SOLANA-HFT — Phase A/B/C Implementation Report

Base: the user-supplied `SOLANA-HFT-main 2.zip` archive.
Scope: Phase A (correctness), Phase B (liquidity topology), Phase C (BAMOS sizing).
Execution remains Dry Run / Shadow; no live transaction submission was enabled.

## Implemented

### Phase A — Correctness
- Local refinement now re-reads the best loan size after each improvement instead
  of continuing to probe around the initial best amount.
- Candidate ordering now prioritizes endpoints and analytical candidates before
  filling the remaining budget with the global geometric/linear grid.
- Missing flash-loan fee fraction no longer silently becomes `Fraction::ZERO`;
  the closed-form warm start is skipped when the fee fraction is unknown.
- CPMM reserve input is no longer treated as a hard depth cap. CPMM depth is
  asymptotic; its reserve-in value is a reference scale, not a maximum input.
- Raydium CPMM `AmmConfig` decoding now validates the Anchor discriminator
  before reading fee offsets.

### Phase B — Liquidity topology
- Added optional `DexAdapter::depth_boundaries`, using only the existing
  `SnapshotView`; it does not introduce RPC or WebSocket calls.
- Meteora DLMM emits cumulative input boundaries for each non-empty hydrated
  bin, including that segment's input capacity, output liquidity, and exact
  fee-free marginal rate.
- Raydium CLMM exposes its first adjacent tick transition as a candidate (not necessarily a liquidity-changing initialized tick).
  Deeper CLMM tick boundaries are intentionally not synthesized until each
  transition can be surfaced from the swap-step walker with quote-parity tests.
- Existing Meteora Bitmap Extension, BinArray map, and account discovery path
  are retained; no duplicate bitmap/PDA implementation was introduced.

### Phase C — BAMOS
- Added boundary-neighbor and segment-interior candidate generation.
- CPMM output boundaries are inverted through the constant-product curve when
  mapping DLMM mid-token boundaries back to loan-token input.
- Added a per-hydrated-bin analytical warm start for CPMM -> DLMM routes:
  advance the CPMM reserves to the preceding cumulative boundary, then apply
  the existing `optimal_single_bin_borrow` model to that bin's rate and output
  capacity. This remains advisory and excludes swap/transfer fees.
- Segment-analytic and raw-boundary hints each receive at most one third of the
  candidate budget and are sampled evenly when there are too many.
- Every selected amount is still validated through the existing exact
  `evaluate_loop`/protocol quote path. No approximate result is executable.

## Files changed

- `crates/arb-strategy/src/optimizer.rs`
- `crates/arb-protocol-interface/src/lib.rs`
- `crates/arb-meteora-dlmm/src/lib.rs`
- `crates/arb-raydium/src/clmm.rs`
- `crates/arb-raydium/src/cpmm.rs`
- `README.md`
- `FILE-INVENTORY.md`
- `docs/16-boundary-aware-sizing.md`

No Cargo dependency or `Cargo.lock` change was made.

## Added regression tests

- Local candidate priority preserves endpoints and analytic hints.
- Boundary candidates include both sides of the discrete transition.
- Segment-analytic candidates are sampled before global-grid fill.
- CPMM inverse boundary mapping matches a hand calculation and rejects the
  asymptote.
- CPMM reserve reference is not treated as a hard cap.
- Finite hydrated leg-A DLMM depth remains a valid cap.
- CPMM AmmConfig decoder accepts the correct discriminator and rejects a
  corrupted discriminator.

## Validation performed in this packaging environment

- All 18 TOML files parsed successfully.
- `git diff --check` passed.
- `Cargo.lock` is byte-identical to the supplied archive.
- The new `DepthBoundary` type has exactly two adapter constructors (Meteora
  and CLMM) plus its type declaration.
- No Rust toolchain (`cargo`, `rustc`, `rustfmt`) is installed in this
  environment. Therefore `cargo fmt`, `cargo check`, `cargo clippy`, and
  `cargo test` have **not** been run here. Do not treat this ZIP as a
  compile-verified or production-ready release.

## Known scope limits

- CLMM currently supplies the first tick boundary only, not every initialized
  tick transition.
- The analytical per-segment model is fee-free for DEX legs. Exact SDK quotes
  apply the actual fees and rounding before a candidate can be selected.
- Segment analytical candidates are generated only for CPMM -> DLMM.
- Jito landing telemetry, persistence, and realized-PnL reconciliation are
  Phase D and are not part of this Phase A/B/C archive.

## Suggested branch validation

```bash
cargo fmt --check
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
```

Keep `ARB_LIVE=0` and `DRY_RUN=true` while validating this branch. Review the
resulting test logs before opening the PR.
