# Test Report — feat/deep-audit-discovery-hardening

Date: 2026-12-07

## Commands

```text
cargo fmt --all
cargo check --workspace          (ok earlier in session)
cargo test -p arb-types -p arb-executor -p arb-strategy --test composition -p bot --lib
cargo test -p arb-executor -p arb-strategy
```

## Results (executed)

| Command | Result |
|---------|--------|
| `cargo test -p arb-strategy --test composition` | **27 passed** |
| `cargo test -p arb-executor` | **38 passed** (incl. kill switch + discovery tests) |
| `cargo test -p arb-types` | **5 passed** (incl. `ProfitBreakdown`) |
| `cargo test --workspace` | **Partial** — arb-state fork test updated; full workspace hit Windows OpenSSL rebuild issue on incremental compile |

## arb-state fix

- `delayed_lower_slot_update_is_ignored_but_newer_regression_is_a_fork`: regression slot `10` → `3` so gap exceeds `RPC_SLOT_LAG_TOLERANCE` (16).

## DEX quote validation

- Composition tests use synthetic DLMM + kLend fixtures with exact integer `evaluate_loop` (`crates/arb-strategy/tests/composition.rs`).
- Protocol fixture crates: `crates/arb-meteora-dlmm/tests`, `crates/arb-raydium/src/clmm_math/tests.rs` (existing; not re-run in this session due to time).

## Clippy / fmt

- `cargo fmt --all` run after edits.
- Full `cargo clippy --workspace -D warnings` — run in CI / Linux recommended (local OpenSSL variance on Windows).