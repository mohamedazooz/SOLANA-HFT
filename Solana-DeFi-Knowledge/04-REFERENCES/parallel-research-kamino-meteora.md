# Parallel Research Brief — KLend and Meteora

Retrieved: 2026-12-10
Classification: Source-cited synthesis. Claims below distinguish documentation from source-code checks; URLs are the research citations.


## Mainnet program IDs (maintainer-published; not live binary verification)

| Program | ID | Official references |
|---|---|---|
| Kamino KLend | `KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD` | https://docs.kamino.com/build/resources/program-addresses · https://github.com/Kamino-Finance/klend · https://github.com/Kamino-Finance/klend-sdk |
| Meteora DLMM | `LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo` | https://docs.meteora.ag/developer-guides/dlmm · https://github.com/MeteoraAg/dlmm-sdk |
| Meteora DAMM v2 | `cpamdpZCGKUy5JxQXB4dcpGPiikHawvSWAd6mEn1sGG` | https://docs.meteora.ag/developer-guides/damm-v2 · https://github.com/MeteoraAg/damm-v2 · https://github.com/MeteoraAg/damm-v2-sdk |
| Meteora DBC | `dbcij3LWUppWqq96dh6gJWwBifmcGfLSB5D4DuSMaqN` | https://docs.meteora.ag/developer-guides/dbc · https://github.com/MeteoraAg/dynamic-bonding-curve |

## Kamino flash-loan semantics

**OFFICIAL_DOCUMENTED / SOURCE_CODE_VERIFIED:** KLend flash borrow and repay must be in the same Solana transaction; swaps can be placed between them. Repay references the borrow's zero-based position in the final top-level instruction list, so inserting compute-budget/setup instructions requires updating the index. TypeScript SDK helper `getFlashLoanInstructions` accepts `borrowIxIndex` and returns borrow/repay instructions. Rust `klend-interface` exposes `ReserveInfo::from_account_data` and `helpers::flash::flash_loan`. KLend errors cover missing/invalid repay and CPI/multiple flash-loan restrictions; construct the pair as top-level instructions and confirm current reserve config/liquidity. Sources: https://kamino.com/docs/build/developers/borrow/operations/advanced-concepts/flash-loans · https://raw.githubusercontent.com/Kamino-Finance/klend/master/libs/klend-interface/src/helpers/flash.rs · https://github.com/Kamino-Finance/klend/blob/master/programs/klend/src/state/reserve.rs

## Meteora DLMM

**OFFICIAL_DOCUMENTED:** Each bin has a fixed price; swaps can cross bins. Bin arrays hold bins; bitmap and bitmap-extension locate arrays, while extension does not contain liquidity. SDK `getBinArrayForSwap` selects direction-specific arrays; `swapQuote` returns fields including consumed input, output, minimum output and bin-array pubkeys. `swapForY=true` denotes X→Y. Sources: https://docs.meteora.ag/core-products/dlmm/formulas · https://docs.meteora.ag/developer-guides/dlmm/program/instructions · https://docs.meteora.ag/developer-guides/dlmm/typescript-sdk/reference · https://docs.meteora.ag/developer-guides/dlmm/typescript-sdk/examples

**SOURCE_CODE_VERIFIED:** SDK walks from active bin and uses bitmap extension for far arrays when present; quote may fail if required arrays are unavailable unless partial fill is enabled. Dynamic fee combines base and volatility-dependent variable components; fee evolves during bin traversal. Verify signed array indexes, bitmap edges and account ordering against pinned SDK/IDL. Sources: https://github.com/MeteoraAg/dlmm-sdk/blob/main/ts-client/src/dlmm/index.ts · https://github.com/MeteoraAg/dlmm-sdk/blob/main/commons/src/extensions/bin_array_bitmap.rs

## DAMM v2 and DBC

**OFFICIAL_DOCUMENTED:** DAMM v2 supports configured base-fee modes and optional volatility-responsive dynamic fees; fee collection mode determines the paying token, and protocol/referral allocations split trading fee rather than necessarily adding separate fees. Token-2022 support is extension-allowlisted, not universal; transfer fees and hook requirements must be evaluated independently. Sources: https://docs.meteora.ag/core-products/damm-v2/fees/overview · https://docs.meteora.ag/core-products/damm-v2/formulas · https://docs.meteora.ag/core-products/damm-v2/token-2022-support · https://github.com/MeteoraAg/damm-v2/tree/main/programs/cp-amm

**OFFICIAL_DOCUMENTED:** DBC SDK `swapQuote2` and `swap2` support exact-in/partial-fill/exact-out paths; transfer-hook builder is distinct. Reaching migration threshold makes a curve eligible to migrate, not proof destination pool already exists. New configurations use DAMM v2; verify the destination pool and quote it independently. Sources: https://docs.meteora.ag/developer-guides/dbc/typescript-sdk/reference · https://docs.meteora.ag/core-products/dbc/migration-and-liquidity · https://docs.meteora.ag/developer-guides/dbc/program/instructions

## Engineering conclusions

- Build separate adapters for DLMM, DAMM v2, DBC and KLend; never normalize away consumed input, token transfer fees or fee direction.
- Same-slot immutable state for every route leg; include bitmap extension/bin arrays and all relevant tick arrays.
- Simulate the exact final top-level transaction with KLend repayment instruction index recomputed after all setup instructions.
- Verify program IDs against official current docs and deployed cluster; the IDs above are maintainer-published, not independent live verification.
- Pin SDK/IDL commits; use official PDA derivation helpers; do not invent seeds or exact fees.
