# Kamino kLend Flash-Loan Execution

## 1. Pure Reserve Adapter (`crates/arb-kamino-klend`)
`KaminoKlendAdapter` implements `FlashLoanSource` against immutable `SnapshotView` snapshots (`AGENTS.md #6`).

### Reserve Decoding & Safety Gates
`decode_reserve` and `validate_flash_loanable` reject reserves unless ALL conditions hold:
- Owner equals `self.program_id` (`KLEND_PROGRAM_ID`).
- Anchor/KLend `from_account_data::<Reserve>` succeeds (discriminator, size, alignment).
- `reserve.config.status == 0` (`Active`).
- `reserve.config.fees.flash_loan_fee_sf != u64::MAX` (`FLASH_LOAN_DISABLED_SENTINEL`).
- `available_liquidity() >= amount` and `amount > 0`.

### Origination Fee Precision (`U68F60` / `SF60`)
Fee calculation uses `fixed::types::U68F60` matching `ReserveFees::calculate_fees` (exclusive path, no referrer):
- For zero-fee active reserves (`flash_loan_fee_sf == 0`):
  - `calculate_origination_fee` returns `Ok(0)`.
  - `flash_fee_fraction_for` returns `Some((0, 1u64 << 60))` so downstream sizers can still recognize the reserve as flash-loanable at 0 fee rather than treating it as unavailable (`None` is reserved strictly for disabled/inactive reserves).
- For non-zero fee reserves: exact `U68F60` arithmetic with checked overflow handling (`MathError`).

## 2. Atomic Transaction & Instruction Order
In `crates/arb-tx/src/lib.rs`, `compose_flash_arb` (2-pool) and `compose_multi_hop_flash_arb` (`2..=6` pools) build the canonical atomic instruction sequence:

1. Optional `[Jito tip transfer]` (`system_instruction::transfer`, `>= MIN_BUNDLE_TIP_LAMPORTS = 1_000` when `tip_lamports > 0`).
2. `FlashBorrowReserveLiquidity` (`borrow_index` = index of this instruction in the message).
3. `Swap_0` ... `Swap_{n-1}` (chained exact-in swaps where hop `i` outputs into the next hop's input ATA).
4. `FlashRepayReserveLiquidity` (`borrow_instruction_index = borrow_index`), transferring principal + origination fee back to `pdas.liquidity_supply_vault` and `pdas.fee_vault`.

## 3. Digest & Repayment Invariants
- **Digest Parity:** `build_flash_instructions` re-computes `AccountSnapshot::data_digest()` for `[reserve, lending_market, liquidity.mint_pubkey]` and rejects any drift vs `FlashLoanTerms.provenance.account_digests`.
- **Closing-Leg Guard (`TxExecutionLimits` & `compose_flash_arb`):** `min_amount_out` on the final swap MUST satisfy `min_out_final >= total_repayment` (principal + flash origination fee), ensuring an unprofitable execution reverts atomically on-chain rather than draining collateral or failing unexpectedly.
- **No Referrer Accounts:** Both borrow and repay omit `referrer_token_state` and `referrer_account` (`None`), keeping exact parity with the fee computation.
