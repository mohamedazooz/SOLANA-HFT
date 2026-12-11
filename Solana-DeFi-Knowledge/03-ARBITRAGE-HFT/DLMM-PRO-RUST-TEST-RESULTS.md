# DLMM Pro Rust Commons — Test Results

**Repository:** `MeteoraAg/dlmm-pro-sdk`  
**Commit:** `908b1d8c46c26b86b0b42ad3ce2a6db787a238a8`  
**Crate:** `dlmm-pro-commons 0.1.1`  
**Command:** `cargo test -p dlmm-pro-commons -- --nocapture`  
**Initial successful toolchain:** installed stable Rust `1.100.0` (the source's declared Rust 1.94.0 toolchain is being installed for a second reproducibility run).

## Result

**PASS — 43 tests, 0 failures.**

- 29 unit tests passed.
- 14 LiteSVM on-chain integration tests passed.
- 0 ignored; 0 failed.
- Doc tests: 0 tests, successful.
- `cargo test --no-run` also completed successfully.

## Unit tests (29)

- Activation: bonding-curve liquidity hold, open activation, time-based action gates.
- Bitmap extension: boundary offsets, invalid inline/out-of-range indexes.
- Safe math: down-scale ceil, shift boundaries, u320→u192 cast success/failure.
- Liquidity: amount calculations from current tick.
- Quote fee split: zero-output limit-order fee paths, protocol allocation, referral on/off.
- Remaining accounts: one slice per non-empty list in account order.
- Rewards: index bounds, slot branches, delta caps/saturation.
- State layout: header/tail struct sizes match program init space.
- Tick arrays: extension requirement, traversal boundaries, ascending/descending order, deduplication, extension offsets.
- Token-2022: legacy mint behavior and transfer-hook PDA resolution.
- Errors: Rust variants match IDL errors.

## LiteSVM on-chain integration tests (14)

1. `quote_exact_in_matches_onchain_swap_up_with_bitmap_extension`
2. `quote_exact_in_matches_onchain_swap_down_with_bitmap_extension`
3. `quote_exact_in_matches_onchain_swap_with_liquidity_mining`
4. `quote_exact_in_matches_onchain_swap_across_tick_arrays`
5. `quote_exact_in_matches_onchain_swap_with_fees_on_input`
6. `quote_exact_in_matches_onchain_swap_with_limit_order`
7. `quote_exact_in_matches_onchain_swap_across_dynamic_fee_regimes`
8. `claimable_fees_match_onchain_claim`
9. `quote_exact_in_matches_onchain_swap_with_transfer_fee`
10. `quote_exact_in_respects_time_based_activation`
11. `quote_exact_in_reports_amount_left_where_the_program_rejects_the_swap`
12. `quote_fee_split_matches_onchain_with_partner_and_referral`
13. `quote_exact_in_rejects_accounts_of_another_pool`
14. `claimable_rewards_match_onchain_claim`

These are genuine local LiteSVM executions against the pinned program fixture and compare the Rust quote/fee/reward calculations with program behavior. They cover bitmap-extension traversal, multi-array swaps, dynamic fees, transfer fees, limit orders, activation, partial-fill rejection and referral fee splits.

## Scope limitation

LiteSVM is a deterministic local validator/runtime using the program fixture committed with the SDK. These tests do **not** prove that the current Devnet deployment is byte-for-byte identical to the fixture, and they do not replace the pending live Devnet simulation and signed transaction test. The separate Devnet TypeScript quote smoke test is recorded in `DEVNET-DLMM-PRO-QUOTE-REPORT.md`.

## Toolchain reproducibility

The repository pins Rust `1.94.0` in `rust-toolchain.toml`. The first successful test run used installed stable Rust `1.100.0` to avoid automatic toolchain download. A second run under exact Rust 1.94.0 is pending installation; do not describe the initial run as having used the pinned toolchain.


The exact pinned Rust 1.94.0 rerun remains pending: rustup installed partial toolchain components but did not complete the rustc component download. The completed 43-test pass used stable Rust 1.100.0. The repository's pinned toolchain file is preserved, and this toolchain difference is an explicit validation limitation.
