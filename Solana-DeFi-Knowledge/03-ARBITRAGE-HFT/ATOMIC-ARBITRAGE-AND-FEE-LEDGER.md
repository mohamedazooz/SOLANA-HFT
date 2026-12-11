# Atomic Flash-Loan Arbitrage — Engineering Model

**Classification:** Mixed: documented protocol primitives + derived accounting model + engineering recommendations. This is not a profitability guarantee.

## 1. Atomic execution invariant
A flash-loan arbitrage route must borrow, execute every swap leg, repay principal and required fee, and satisfy all token/account constraints in one atomic transaction (or protocol-supported atomic instruction sequence). If any instruction fails, Solana transaction atomicity reverts state changes. Confirm the lender's exact instruction ordering and repayment semantics from its current official SDK/program source before implementation.

Typical conceptual sequence:
1. Resolve market/reserve and borrow source.
2. Build flash-loan borrow instruction(s).
3. Execute swap leg A (e.g. Meteora DLMM).
4. Execute swap leg B (e.g. Raydium CLMM/CPMM or another venue).
5. Ensure repayment account has principal + lender fee.
6. Execute lender repay instruction and validate postconditions.
7. Include required compute-budget, ATA/WSOL, memo, transfer-hook and tip instructions in correct positions.
8. Simulate and inspect logs, account locks, CU and final token deltas.

## 2. One fee ledger, one subtraction
Use raw integer token units (u64/u128 or wider checked intermediate arithmetic); never use floating point in the execution accounting path.

```text
gross_profit_raw = final_output_raw - initial_input_raw

pool_fees_raw            = sum(each venue's actually charged fee, once)
flash_loan_fee_raw       = lender fee, once
token_transfer_fees_raw  = Token-2022 transfer fees across each transfer, once
base_network_fee_lamports
priority_fee_lamports
jito_tip_lamports
other_execution_costs_lamports

net_profit_quote =
    gross_profit_quote
  - pool_fees_quote
  - flash_loan_fee_quote
  - token_transfer_fees_quote
  - base_network_fee_quote
  - priority_fee_quote
  - jito_tip_quote
  - other_costs_quote
```

Important: quote APIs often return amounts that are already net of some pool fees. Determine whether each amount is pre-fee or post-fee. Do not subtract quote-embedded fees again. Conversely, don't assume quote output accounts for Token-2022 transfer fees, lender fees, network costs, or Jito tips.

Convert lamport costs into the route's quote currency using a same-snapshot SOL/quote price and conservative rounding. Keep the original lamport values in the ledger.

## 3. Profit gates
- Require `net_profit_raw > min_profit_raw` after all known costs and conservative rounding.
- Add safety margin for state movement, price impact, fee changes, priority fee, and simulation drift.
- Reject unknown fee components; “unknown” is not zero.
- Apply max input, daily loss, hourly loss, and route-account limits independently.
- Profit floor must be applied after all costs, not to gross spread.

## 4. Quote contract (adapter boundary)
Each protocol adapter should return a normalized quote with:
- input mint, output mint, exact input or exact output mode;
- requested amount and consumed amount;
- gross and net output (if source exposes both);
- pool fee, protocol/fund/creator/host fee breakdown;
- Token-2022 transfer fee estimate and hook requirements;
- price impact, end price, slippage bound;
- all required account metas, writable flags, lookup-table candidates;
- slot/context slot and state version/hash;
- compute estimate if measured, otherwise explicitly unknown;
- source SDK/program version and quote timestamp.

Never collapse different fee types into one opaque `fee` field.

## 5. Route sizing
For each candidate input size, simulate the full route against the same immutable snapshot. Use bounded search over integer raw amounts; do not assume constant-product closed-form math applies to DLMM bins or CLMM ticks. Recompute at every relevant bin/tick boundary and fee-schedule transition. Optimize expected net output subject to:
- available liquidity at each leg;
- flash-loan borrow limit;
- token mint decimals and transfer constraints;
- max account metas / transaction size;
- compute budget;
- minimum net profit and risk constraints.

A coarse scan can bracket the optimum; refine with integer search or derivative-free optimization, but each candidate must use protocol-accurate quote math.

## 6. Execution costs
- Base transaction fee is distinct from prioritization fee.
- Priority fee depends on compute-unit price and requested/consumed CU under Solana fee rules; use current runtime documentation and actual transaction parameters.
- Jito tip is a separate transfer/payment to the selected tip account; don't fold it into priority fee.
- Compute-unit limit and price are transaction instructions; CU consumption is a resource constraint and price contributes to priority cost.
- Account contention and writable hot accounts can affect landing probability even when the nominal fee is high.

## 7. Required test vectors
- exact-in and exact-out for each pool adapter;
- fee-on-input and fee-on-output cases;
- dynamic fee at low/high volatility and boundary transitions;
- creator/protocol/fund/host fee paths;
- Token-2022 transfer-fee mint and transfer-hook mint;
- rounding at decimals boundaries;
- lender borrow/repay same transaction;
- failed intermediate swap reverts atomic route;
- stale slot / mixed slot rejection;
- transaction account/size/CU limit rejection.
