# Kamino KLend Flash Loan — Exact Instruction Contract

**Pinned program source:** `Kamino-Finance/klend@c3258aaab68c1820fb0e34cab33d0d5e09ebf118`  
**KLend program:** `1.28.1`  
**Interface crate:** `klend-interface 0.12.0`

## Instruction arguments

### `flashBorrowReserveLiquidity`
- `liquidityAmount: u64`

### `flashRepayReserveLiquidity`
- `liquidityAmount: u64`
- `borrowInstructionIndex: u8`

The repay index is the position of the borrow instruction in the **final transaction instruction array**, not a count of only Kamino instructions. If the borrow is the first transaction instruction, its index is 0. If compute-budget or setup instructions precede it, adjust the index accordingly.

## Borrow account metas in IDL order

| # | Account | Writable | Signer | Note |
|---:|---|---:|---:|---|
| 1 | `userTransferAuthority` | No | Yes | User signer |
| 2 | `lendingMarketAuthority` | No | No | Market PDA |
| 3 | `lendingMarket` | No | No | Market |
| 4 | `reserve` | Yes | No | Reserve state |
| 5 | `reserveLiquidityMint` | No | No | Borrowed mint |
| 6 | `reserveSourceLiquidity` | Yes | No | Reserve vault |
| 7 | `userDestinationLiquidity` | Yes | No | User receives principal |
| 8 | `reserveLiquidityFeeReceiver` | Yes | No | Fee receiver |
| 9 | `referrerTokenState` | Yes | No | Optional |
| 10 | `referrerAccount` | Yes | No | Optional |
| 11 | `sysvarInfo` | No | No | Instructions sysvar |
| 12 | `tokenProgram` | No | No | Token program |

## Repay account metas in IDL order

| # | Account | Writable | Signer | Note |
|---:|---|---:|---:|---|
| 1 | `userTransferAuthority` | No | Yes | Same signer |
| 2 | `lendingMarketAuthority` | No | No | Same market PDA |
| 3 | `lendingMarket` | No | No | Same market |
| 4 | `reserve` | Yes | No | Same reserve |
| 5 | `reserveLiquidityMint` | No | No | Same mint |
| 6 | `reserveDestinationLiquidity` | Yes | No | Reserve receives repayment |
| 7 | `userSourceLiquidity` | Yes | No | User repayment source |
| 8 | `reserveLiquidityFeeReceiver` | Yes | No | Same fee receiver |
| 9 | `referrerTokenState` | Yes | No | Optional |
| 10 | `referrerAccount` | Yes | No | Optional |
| 11 | `sysvarInfo` | No | No | Instructions sysvar |
| 12 | `tokenProgram` | No | No | Token program |

## Program-enforced transaction invariants

The pinned `flash_ixs.rs` source confirms the following:

1. Borrow and repay are forbidden through CPI; both must be top-level transaction instructions.
2. During borrow, the program scans later transaction instructions and requires a matching repay.
3. Multiple flash borrows or multiple flash repays in the same transaction are rejected.
4. The repay instruction must reference the exact borrow instruction index.
5. The indexed instruction must target the same KLend program and carry the flash-borrow discriminator.
6. Borrow and repay principal amounts must match exactly.
7. The reserve at account index 3 must match.
8. Borrow and repay account arrays must have the same number of accounts and every corresponding public key must match in order.
9. The borrow instruction must appear before the repay instruction.
10. The borrow/repay pair is validated through the Instructions sysvar; building two valid instructions in isolation is not sufficient.

Swap instructions may sit between borrow and repay. The pair does not need to be adjacent, but the final transaction must contain the one matching repay and satisfy all checks.

## Correct atomic route layout

A safe instruction assembly pattern is:

1. Compute-budget instructions (if any).
2. Any required setup instructions.
3. KLend flash borrow.
4. One or more DEX swap instructions.
5. KLend flash repay.
6. Optional cleanup instructions, only if they do not violate program-specific transaction checks.

After all instructions are assembled, compute the final index of the borrow instruction and encode it into `flashRepayReserveLiquidity.borrowInstructionIndex`. Do not hardcode 0 before compute-budget/setup instructions are finalized.

## Fee ledger and balance invariant

The `liquidityAmount` passed to borrow and repay is the principal amount and must match. The fee is an additional repayment cost; it is not a larger `liquidityAmount` in the matching check.

Track independently:
- principal borrowed and principal returned;
- KLend flash-loan fee;
- DEX pool fees and dynamic fees;
- Token-2022 input/output transfer fees;
- priority fee and Jito tip;
- ATA rent / account creation cost where relevant;
- any referral fee allocation.

The final user/reserve balance reconciliation must show principal plus required fee paid, and no component may be deducted twice.

## Source references

- `04-REFERENCES/Kamino-Finance-klend-sdk-src-idl-klend.json`
- `04-REFERENCES/Kamino-Finance-klend-libs-klend-interface-src-helpers-flash.rs`
- `04-REFERENCES/Kamino-Finance-klend-programs-klend-src-lending_market-flash_ixs.rs`
- `04-REFERENCES/Kamino-Finance-klend-libs-klend-interface-examples-flash_loan.rs`
