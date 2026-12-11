# Protocol Quote Math — DLMM, DAMM v2, DBC and Kamino

**Purpose:** normalize protocol quotes without erasing protocol-specific math. This document is an engineering synthesis, not a replacement for each program's exact integer implementation.

## Evidence labels
- `OFFICIAL_DOCUMENTED`: formula or behavior described by protocol docs.
- `SOURCE_CODE_VERIFIED`: behavior visible in captured official source/IDL.
- `DERIVED_FORMULA`: arithmetic normalization derived from those rules.
- `ENGINEERING_RECOMMENDATION`: safe integration guidance.
- `UNVERIFIED_VERSION_SENSITIVE`: must be rechecked against deployed code and pinned SDK.

## Meteora DLMM

### Price and per-bin swap
**OFFICIAL_DOCUMENTED:** bin price is geometric by bin ID:
`P_i = (1 + bin_step / 10,000)^i`, represented in Q64.64. Bin step is in basis points. The actual program uses fixed-point integer math and explicit rounding.

For one bin, conceptually:
- X to Y: `out_y = floor(in_x * P)`
- Y to X: `out_x = floor(in_y / P)`
- Exact-out inverse uses ceiling on required input.

The bin behaves like fixed-price liquidity while output liquidity remains. Price impact arises as the swap consumes liquidity and traverses other bins.

### Fee calculation
**OFFICIAL_DOCUMENTED:** total fee rate is capped:
`total_fee_rate = min(base_fee_rate + variable_fee_rate, MAX_FEE_RATE)`
The current formula page describes fee-rate precision as 1e9, with `FEE_DENOMINATOR=1,000,000,000` and `MAX_FEE_RATE=100,000,000` (10%). Treat constants as version-sensitive and verify against the SDK/program version pinned by the project.

Variable fee depends on the volatility accumulator and configured control; volatility reference decays with elapsed time. It is not a static pool-wide bps value.

Fee amount depends on whether the supplied amount already includes the fee:
- fee included in gross input: `fee = ceil(gross_in * rate / denominator)`
- fee added on top of a net amount: `fee = ceil(net_in * rate / (denominator - rate))`

Collect Fee Mode determines which direction/form applies. Never assume all quotes use the same fee-on-input semantics.

### Fee allocation
The trading fee is allocated to LP/protocol/host and, for limit-order pools, may be split by liquidity source. These allocations are not extra trader fees to subtract again if the quote's output already reflects the total trading fee.

## Meteora DAMM v2

**OFFICIAL_DOCUMENTED:** the pool uses constant-product behavior, optionally constrained by a price range. Fee configuration can combine one base-fee mode, optional dynamic fee, protocol fee and referral fee settings. Supported base-fee schedulers include time and market-cap modes; dynamic fee responds to volatility.

**SOURCE_CODE_VERIFIED:** the program README documents Token-2022 support for metadata-pointer and transfer-fee extensions permissionlessly; other extensions may require token-badge allowlisting. Transfer-fee extensions are not the same thing as pool trading fees.

**ENGINEERING_RECOMMENDATION:** the quote adapter must load pool/config/position-related state needed by the swap, collect-fee mode, token program IDs, mint extension data and any remaining accounts required by the exact swap path. Do not derive quote output from only x*y=k if pool price bounds, dynamic fee or token transfer effects apply.

## Meteora DBC

**OFFICIAL_DOCUMENTED:** DBC uses a configurable virtual bonding curve with one or more price/liquidity segments. A pool may use fixed, scheduled, rate-limited and/or dynamic fee behavior, and can migrate to DAMM v2 after its configured graduation condition.

**SOURCE_CODE_VERIFIED:** official Rust SDK exposes separate exact-in, exact-out and partial-fill quote modules, plus a separate transfer-fee helper. This separation is important: quote math and Token-2022 transfer fee calculation are distinct responsibilities.

**ENGINEERING_RECOMMENDATION:** a DBC quote must include current virtual reserves/curve segment, config, activation time/slot, fee scheduler state, dynamic fee state, collect-fee mode, token mint extensions and transfer-hook remaining accounts. Graduation eligibility is not proof that a destination DAMM pool is already initialized or tradable.

## Kamino KLend flash loan

**SOURCE_CODE_VERIFIED:** the official Rust helper builds a borrow/repay instruction pair. Both must be in one transaction; arbitrary swap instructions can be placed between them. The repay helper receives the borrow instruction's index in the final top-level instruction list.

**ENGINEERING_RECOMMENDATION:** obtain the current reserve state and the program's applicable flash-loan fee calculation. Do not hard-code a universal fee rate. Recompute the borrow index after inserting compute-budget, ATA, memo, token setup or other instructions. Validate the exact final instruction sequence by simulation.

## Normalized quote contract

Every adapter should return:
- mint_in, mint_out, amount_mode (ExactIn / ExactOut), requested_amount_raw;
- consumed_input_raw, output_before_transfer_fee_raw, output_after_transfer_fee_raw;
- pool_fee_raw and fee_token, fee_on_input, fee_rate_precision;
- protocol_fee_share, referral/host fee and creator/fund allocations (as allocations, not automatically additive costs);
- token_transfer_fee_in_raw, token_transfer_fee_out_raw, hook_accounts;
- price_impact, end_price, slippage threshold;
- required accounts, writable flags, lookup-table candidates;
- context_slot, account versions/hashes, SDK/program version.

Unknown fee fields must be `unknown`, never silently zero.

## Sources
- https://docs.meteora.ag/core-products/dlmm/formulas
- https://docs.meteora.ag/core-products/dlmm/collect-fee-mode
- https://docs.meteora.ag/core-products/damm-v2/formulas
- https://docs.meteora.ag/core-products/damm-v2/fees/overview
- https://docs.meteora.ag/core-products/damm-v2/token-2022-support
- https://docs.meteora.ag/core-products/dbc/formulas
- https://docs.meteora.ag/core-products/dbc/token-2022-support
- https://github.com/MeteoraAg/dynamic-bonding-curve/tree/main/dynamic-bonding-curve-sdk/src
- https://github.com/Kamino-Finance/klend/blob/master/libs/klend-interface/src/helpers/flash.rs
