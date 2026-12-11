# Kamino KLend Flash-Loan SDK and Program Contract

## Pinned baseline

- TypeScript SDK: `@kamino-finance/klend-sdk 13.0.3`
- SDK commit: `Kamino-Finance/klend-sdk@6a26d6f1b5afb29953ffd139ee8c0c4ca5f26ce6`
- Program commit: `Kamino-Finance/klend@c3258aaab68c1820fb0e34cab33d0d5e09ebf118`
- Program crate: `kamino_lending 1.28.1`
- Rust interface: `klend-interface 0.12.0`
- Program ID: `KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD`
- SDK package.json blob: `2747a33188ec97d29518afc89120654a045a5e2c`
- SDK yarn.lock blob: `68a46b40568e1571a517699358963a2665ca9f8a`

SDK and program are separate releases and use different dependency baselines. SDK package manifest declares Anchor `^0.28.0` and Solana Kit `^2.3.0`; the program workspace uses Anchor `0.29.0` and Solana `~1.17.18`. Do not force these into one workspace dependency resolution.

## Generated SDK instruction ABI

Source files:
- `Kamino-Finance-klend-sdk-src-codegen-klend-instructions-flashBorrowReserveLiquidity.ts`
- `Kamino-Finance-klend-sdk-src-codegen-klend-instructions-flashRepayReserveLiquidity.ts`

### Flash borrow

- Discriminator bytes: `[135,231,52,167,7,52,212,193]`.
- Instruction data: discriminator + `liquidityAmount: u64`.
- Account order:
  1. userTransferAuthority (signer)
  2. lendingMarketAuthority
  3. lendingMarket
  4. reserve (writable)
  5. reserveLiquidityMint
  6. reserveSourceLiquidity (writable)
  7. userDestinationLiquidity (writable)
  8. reserveLiquidityFeeReceiver (writable)
  9. referrerTokenState (optional; program ID placeholder if absent)
  10. referrerAccount (optional; program ID placeholder if absent)
  11. instruction sysvar
  12. token program
  13. remaining accounts

### Flash repay

- Discriminator bytes: `[185,117,0,203,96,245,180,186]`.
- Instruction data: discriminator + `liquidityAmount: u64` + `borrowInstructionIndex: u8`.
- Account order mirrors borrow, but the liquidity token accounts are reversed:
  1. userTransferAuthority (signer)
  2. lendingMarketAuthority
  3. lendingMarket
  4. reserve (writable)
  5. reserveLiquidityMint
  6. reserveDestinationLiquidity (writable)
  7. userSourceLiquidity (writable)
  8. reserveLiquidityFeeReceiver (writable)
  9. referrerTokenState (optional placeholder if absent)
  10. referrerAccount (optional placeholder if absent)
  11. instruction sysvar
  12. token program
  13. remaining accounts

## Program-enforced transaction invariants

Verified in pinned program source `programs/klend/src/lending_market/flash_ixs.rs`:

1. Flash borrow and flash repay cannot be invoked through CPI.
2. The repay's `borrowInstructionIndex` must point to an earlier instruction in the same transaction.
3. The referenced instruction must target the KLend program and carry the flash-borrow discriminator.
4. Borrow and repay liquidity amounts must match exactly.
5. Borrow and repay reserve public keys must match.
6. Borrow and repay account counts must match, and every account public key must match at every corresponding index.
7. After the borrow, the program scans later instructions for the matching repay. It rejects multiple flash borrows, multiple repays and missing repay.
8. The final transaction index must fit the repay ABI's `u8` index.

**Implementation consequence:** construct the final instruction vector before encoding repay. Compute the borrow instruction's actual zero-based position after all compute-budget, setup, ATA, swap and other pre-borrow instructions have been placed. Do not assume the borrow is index 0. If you later insert/reorder instructions, rebuild repay with the new index and rerun simulation.

## SDK-side flash-borrow selection

The pinned SDK's `src/lending_operations/swap_flash_borrow_selection.ts`:
- checks that flash loans are enabled on the reserve;
- checks available reserve liquidity against the exact required lamports;
- compares candidate source/target reserves for swap-collateral and swap-debt flows;
- accounts for slippage and mint decimals;
- sizes fixed-term debt close paths to include early-repay penalties;
- uses reserve liquidity value (available token amount × oracle price) for liquidity-based selection;
- uses `reserve.calculateFees(..., FeeCalculation.Inclusive, referralFeeBps, false)` for inclusive fee sizing, separating protocol and referrer fee components.

The SDK's selection helper is not a guarantee that the final transaction will succeed. Refresh reserve/obligation/oracle data at one consistent ledger instant, validate all account metas, calculate the exact repay amount and simulate the final transaction.

## Quote and fee integration requirements

- Track borrowed principal, protocol flash fee and referrer fee as separate ledger fields.
- Do not subtract the same fee in both the quote adapter and route-level cost ledger.
- Use raw integer lamports for the encoded amount; convert decimals only at explicit token-decimal boundaries.
- Check reserve flash-loan enablement and live available liquidity from the same snapshot used for sizing.
- Keep oracle price, reserve config, referral fee basis points and fixed-term penalty assumptions explicit and slot-bound.
- Include compute-budget instructions before the borrow when desired, then recompute the borrow index.
- Treat the on-chain program checks as authoritative over SDK-side convenience builders.

## Source map

- SDK borrow builder: [source](https://github.com/Kamino-Finance/klend-sdk/blob/6a26d6f1b5afb29953ffd139ee8c0c4ca5f26ce6/src/@codegen/klend/instructions/flashBorrowReserveLiquidity.ts)
- SDK repay builder: [source](https://github.com/Kamino-Finance/klend-sdk/blob/6a26d6f1b5afb29953ffd139ee8c0c4ca5f26ce6/src/@codegen/klend/instructions/flashRepayReserveLiquidity.ts)
- SDK reserve selection: [source](https://github.com/Kamino-Finance/klend-sdk/blob/6a26d6f1b5afb29953ffd139ee8c0c4ca5f26ce6/src/lending_operations/swap_flash_borrow_selection.ts)
- Program flash validation: [source](https://github.com/Kamino-Finance/klend/blob/c3258aaab68c1820fb0e34cab33d0d5e09ebf118/programs/klend/src/lending_market/flash_ixs.rs)

## Test status

This document is source-derived. No live Kamino flash-loan Devnet transaction was executed in this knowledge-base pass. A future integration test must build a real borrow → swap(s) → repay transaction, simulate it, verify exact fee and account deltas, then submit only with a funded disposable Devnet signer.


## Later SOLANA-HFT execution evidence (2026-12-11)

The statement above means this standalone knowledge-base pass did not submit a transaction. A separate audit of the current SOLANA-HFT repository found a historical finalized Devnet transaction with Kamino FlashBorrow → two Meteora DLMM swaps → Kamino FlashRepay. See [SOLANA-HFT integration audit](../03-ARBITRAGE-HFT/SOLANA-HFT-FLASH-LOAN-INTEGRATION-AUDIT.md) for the signature, slot, amount and fee reconciliation. This does not change the fact that no new transaction was executed in this KB pass.
