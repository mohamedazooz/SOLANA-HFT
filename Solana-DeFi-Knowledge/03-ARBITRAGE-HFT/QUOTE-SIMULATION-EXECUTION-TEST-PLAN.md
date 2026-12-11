# Differential Quote / Simulation / Execution Test Plan

## Test goals

Prove that each adapter's off-chain quote is consistent with its exact program version and that the final transaction is executable with the supplied accounts. A quote is not proof of execution profitability.

## DLMM Pro

Use the official `MeteoraAg/dlmm-pro-sdk` repository at commit `908b1d8c46c26b86b0b42ad3ce2a6db787a238a8` and the paired `dlmm_pro 0.1.0` IDL/program fixture.

### Existing upstream test coverage to run

- TypeScript SDK test suite uses Vitest and LiteSVM fixtures.
- Rust commons uses LiteSVM 0.15.2 test dependencies and committed program binaries.
- The official swap tests exercise tick-array traversal, bitmap extension account inclusion, ATA creation and full-input consumption.
- The Rust README documents exact-in quote behavior and dynamic account parsers.

### Required differential cases

1. X-to-Y and Y-to-X exact-in.
2. Single tick array and cross-tick-array traversal.
3. Bitmap extension required vs not required.
4. Empty/sparse tick arrays and missing array rejection.
5. Pool with dynamic fee enabled and disabled.
6. Limit-order fill with nonzero and zero-rounded output.
7. Input/output Token-2022 transfer fees.
8. Transfer-hook mint requiring extra account metas.
9. Activation/allowlist behavior and clock/slot-dependent state.
10. Partial fill (`amountLeft > 0`) must reject transaction construction/execution.
11. Compare execution price, price impact, next sqrt price, next tick, liquidity and net output.
12. Reparse state before the next quote; do not reuse mutated assumptions.

For every case, record:
- snapshot slot and raw account hashes;
- quote inputs and output fields;
- ordered tick arrays and bitmap extension;
- instruction account metas and remaining accounts;
- simulated return data/logs/compute units;
- pre/post token balances and pool state;
- exact difference between quote and execution.

## DAMM v1

Use the pinned `dynamic-amm-quote` test suite as the reference. Add fixtures for:
- constant-product pool;
- stable pool;
- LST/depeg price path;
- dynamic-vault reserve path;
- transfer-fee token if supported by the pinned release;
- rounding boundaries and small/large amounts.

Compare Rust quote output with program simulation and token-balance deltas. Confirm the test pool addresses in upstream tests are cluster-specific before reusing them; do not assume a mainnet fixture is valid on Devnet.

## Kamino flash loan

Use the pinned KLend program and the matching KLend SDK/interface release. Verify:
- `flashBorrowReserveLiquidity` and `flashRepayReserveLiquidity` argument/account layouts;
- repay instruction index/transaction ordering requirement;
- reserve available liquidity and fee calculation;
- source/destination token account ownership and Token-2022 behavior;
- CPI account list, signer seeds, lookup tables and transaction packet size;
- final balance delta covers principal + protocol fee + all swap/execution costs.

Run the complete atomic transaction through simulation. Never submit a borrow leg separately from its repay leg.

## Cluster consistency and snapshot

For all protocols:
- one context slot for pool, reserve, mint, tick/bin arrays and oracle inputs where possible;
- reject incomplete/stale/mixed-slot bundles;
- record account write slots and RPC commitment;
- use identical integer math/rounding between quote and execution;
- use integer raw token amounts; apply decimals only for display.

## Acceptance gates

A protocol adapter is not production-ready until:
1. source versions and program deployment are pinned;
2. IDL/account parser tests pass;
3. quote tests pass against official fixtures;
4. all relevant account-boundary cases pass;
5. simulation succeeds with the exact final account list;
6. Devnet execution confirms balance deltas for a funded disposable test wallet;
7. no fee is omitted or double-subtracted;
8. scanner and executor use the same immutable snapshot and quote provenance.

## Current status

- DLMM Pro program accounts exist on Devnet and a pool-account discovery query returned 249 matching pool accounts at the recorded slot.
- No Devnet quote/simulation/transaction has been run yet.
- No test wallet, funded balance or selected Devnet pool has been committed to the repository.
- The local machine has Git, Rust, Node and pnpm; SDK clone/install and upstream tests are in progress.


## Pinned-source additions
For Kamino KLend 1.28.1, the repay instruction's `borrowInstructionIndex` must be the actual index of the borrow instruction in the final transaction. The program requires exactly one later matching repay, rejects multiple borrow/repay pairs and CPI invocation, matches the principal amount, reserve, account count and every corresponding account public key in order. See `KAMINO-FLASH-LOAN-INSTRUCTION-CONTRACT.md` and the captured `flash_ixs.rs` source.

For DLMM Pro, the literal IDL instruction names are snake_case; generated TS names are camelCase. The on-chain swap has only input and minimum-output amounts plus the typed remaining-account slices. Direction is implied by user input/output token accounts. Transfer-hook remaining-account slices precede tick arrays. See `DLMM-PRO-SWAP-INSTRUCTION-CONTRACT.md`.


## Cross-protocol validation matrix — DAMM v1 + Kamino additions

### DAMM v1 quote-to-simulation
1. Decode the pool from the exact pinned IDL and verify the pool's enabled flag, token mints, vault addresses, vault LP mints/accounts, protocol fee accounts, curve type, fee numerator/denominator and activation/bootstrapping state.
2. Quote ConstantProduct and Stable pools through separate branches. For Stable, include amplification, token multipliers, depeg type, virtual price and cache timestamp; fail closed on stale/missing depeg inputs.
3. Build the exact `swap(in_amount, minimum_out_amount)` with the IDL's 15 ordered accounts. Validate direction from source/destination mint pair and verify vault/LP accounts belong to the selected pool.
4. Simulate the transaction and record input/output token balances, vault deltas, protocol fee account deltas, compute units, logs and program error code.
5. Compare SDK/Rust quote output against simulated output after accounting for Token-2022 transfer fees and integer rounding. Do not compare only gross output if net transfer amounts differ.
6. Execute only on Devnet with disposable funds after simulation passes; reconcile actual token balance deltas and fee accounts from confirmed transaction metadata.

### Kamino flash-loan atomic route
1. Snapshot reserve, market, obligation, mint, token program, oracle and referral-fee inputs at a single context slot/ledger instant.
2. Check reserve flash-loan enablement and available liquidity for the full borrow amount, including fixed-term early-repay funding when applicable.
3. Build the final instruction vector first. Insert compute budget, ATA and setup instructions before borrow as required; then calculate the borrow instruction's final zero-based index.
4. Append swap legs and repay. Encode `borrowInstructionIndex: u8` with the actual index. Verify borrow/repay amount, reserve, account count and every account public key in order are identical.
5. Calculate inclusive flash fees using the reserve's configured fee and referral BPS. Ledger protocol and referrer components separately; never double-subtract.
6. Simulate the complete transaction. Record instruction trace, CU consumption, priority fee, Jito tip (if used), reserve liquidity changes, user token deltas and repay success.
7. Execute only after simulation succeeds and compare actual token deltas with the pre-submit quote. Any quote/simulation/execution mismatch must reject route promotion and preserve a reproducible trace.

### Acceptance fields required for every protocol quote
- cluster, program ID, program deployment slot/hash if obtainable, SDK commit, IDL hash and crate/package lock versions;
- snapshot context slot, per-account slot or write-version where available, Clock slot/time and snapshot skew;
- input mint/amount/raw units, output mint/amount/raw units, decimals and direction;
- gross output, net output, amount left/partial-fill state, min output and slippage;
- each fee component independently (pool trade, protocol, partner/referrer, creator, transfer fee, flash fee, priority fee, Jito tip, base signature fee);
- account metas in order, remaining accounts, lookup tables and serialized transaction bytes;
- simulation error/logs, units consumed, fee estimate, pre/post token balances and final signature/confirmation status.

### Current verified vs pending
- DLMM Pro: 43 local Rust/LiteSVM tests passed; real Devnet quote succeeded. Devnet simulation and signed execution pending.
- DAMM v1: official IDL, TS/Rust manifests, lockfiles and quote test source captured. Rust test checkout failed before compilation due Git connection reset; no test pass claimed.
- Kamino: exact SDK package/lockfile, generated flash borrow/repay builders, reserve selection and program invariant source captured. No live flash-loan transaction simulation/execution in this pass.


## Status correction — latest run supersedes earlier status block
The earlier statements in this document that no Devnet quote had been run and that SDK clone/install was still in progress are historical and superseded by the 2026-12-10 run:
- DLMM Pro SDK quote smoke **did pass** on Devnet for pool `14dugAq7TcLCLpbbcPUQGHbfMtKFXAxL8aDRSnQqKs3J`, 0.001 WSOL → 849.179579 EVY9; see `DEVNET-DLMM-PRO-QUOTE-REPORT.md`.
- No Devnet simulation or signed transaction was completed because the disposable wallet was unfunded and the public airdrop endpoint returned HTTP 410.
- DLMM Pro Rust tests did complete: 29 unit + 14 LiteSVM integration tests passed under Rust 1.100.0. Exact Rust 1.94.0 rerun is blocked by rustup DNS failure.
- DAMM v1 checkout/test and Kamino live flash-loan simulation/execution remain pending; see `00-INDEX/NEXT-STEPS.md`.


## Correction — separate existing SOLANA-HFT Devnet proof (2026-12-11)

The pending status above applies to the Kamino SDK work performed in this standalone knowledge-base pass. A separate current-main SOLANA-HFT repository audit found an already-finalized Devnet atomic transaction: Kamino FlashBorrow → two Meteora DLMM swaps → Kamino FlashRepay. No new transaction was submitted during this review. See [SOLANA-HFT integration audit](SOLANA-HFT-FLASH-LOAN-INTEGRATION-AUDIT.md). The DLMM Pro quote-only smoke remains separate and still has no signed swap proof.
