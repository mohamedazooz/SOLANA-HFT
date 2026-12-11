# SOLANA-HFT Integration Blueprint

**Target repository:** `mohamedazooz/SOLANA-HFT` only. The legacy `SOLANA_FLASHLOAN_ARBITUGE` repository is a separate codebase.

## Architecture boundaries
### Off-chain continuous service
- WebSocket account subscription and reconnect manager.
- Protocol discovery adapters (DLMM, Raydium CLMM, Raydium CPMM and future venues).
- Account decoder + versioned state store.
- Same-slot immutable snapshot builder.
- Quote engine, route graph, size optimizer and net-profit evaluator.
- Transaction planner, account-meta/LUT resolver, CU estimator, simulation and submission policy.
- Telemetry, risk controls and failure-only alerting.

### On-chain atomic path
- Minimal instruction sequence: lender borrow, venue swaps, lender repay, optional required token/memo instructions.
- No network discovery, HTTP fetch, broad scanning or strategy decisions on-chain.
- All preconditions must be encoded in accounts/instructions and enforced by the relevant programs.

## State consistency
- Every leg in a candidate route must read from one coherent snapshot slot (or a rigorously defined bounded context if the protocol/runtime requires it).
- Store slot and write-version metadata per account.
- A missing account, stale account, decode failure, fork rollback or slot skew must invalidate the candidate.
- Do not use a WebSocket-specific bypass that turns max slot skew into an effectively unlimited value.
- Re-evaluate continuously when any dependency account changes; coalesce bursts without dropping the newest state.

## Protocol-specific risk areas
- Meteora DLMM: active bin, bin arrays, bitmap extension, dynamic fee variables, oracle/volatility state, position/liquidity state, token programs and transfer hooks.
- Raydium CLMM: tick arrays, TickArrayBitmapExtension when required, pool/config/observation state, dynamic fee state if applicable.
- CPMM: creator/protocol/fund fee fields and token-program behavior.
- Token-2022: transfer fee and transfer-hook requirements on each relevant transfer.
- Kamino: reserve/market/obligation state, flash-loan fee and exact borrow/repay account semantics.

## Known quote/accounting pitfalls to audit
- Quote output may already include pool fee; prevent double subtraction.
- Distinguish Raydium CLMM trade fee from protocol/fund allocations.
- Include CPMM creator fee where charged.
- Keep Token-2022 transfer fees separate from pool fees.
- Include Kamino flash-loan fee, base fee, priority fee and Jito tip.
- Do not treat a positive pre-fee spread as a positive opportunity.
- Ensure all required DLMM bin arrays and bitmap extension accounts are supplied.
- Reject routes over account/transaction/CU limits instead of silently truncating.

## Acceptance gates
1. Discovery returns candidates for DLMM, CLMM and CPMM without hard-coded pool lists.
2. SDK differential tests compare exact-in/out quotes and all fee fields.
3. Shared immutable snapshot is used by Rust quote path and SDK comparison.
4. Bitmap-extension boundary tests prove traversal beyond the base bitmap.
5. Fee ledger reconciles quote output and raw token deltas with no double subtraction.
6. Simulation records logs, CU, account list and token deltas.
7. Devnet smoke tests prove continuous WebSocket-triggered re-quoting, not one-shot scanning.
8. No profitability claim until repeated simulation and live/devnet execution evidence exists.
