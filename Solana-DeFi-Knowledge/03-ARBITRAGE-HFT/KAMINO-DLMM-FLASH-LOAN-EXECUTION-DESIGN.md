# Kamino KLend + Meteora DLMM Flash-Loan Arbitrage

**Research date:** 2026-12-11  
**Status:** source-backed integration design; no live flash-loan transaction executed.

## Decision

The execution must be one atomic Solana transaction:

1. Compute-budget instructions.
2. Optional required ATA/setup instructions.
3. Kamino KLend flash borrow.
4. Meteora DLMM swap leg(s).
5. Kamino KLend flash repay referencing the actual top-level borrow instruction index.
6. Optional profit guard / tip only after validating exact semantics.

Borrow, swaps and repay must be in the same transaction. Do not split the loan across transactions or Jito bundle members. Atomic rollback does not refund network fees for a processed failed transaction.

## Kamino invariants

- Program ID recorded in the pinned source manifest: KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD.
- Flash borrow and repay are top-level instructions; CPI flash borrow/repay is not accepted by KLend.
- Repay references the borrow instruction index in the final top-level instruction vector.
- Repay instruction amount is the principal; the program calculates and collects the flash fee.
- Borrow and repay must target the same reserve/liquidity context and satisfy the exact account-order contract.
- Optional referrer accounts may require positional placeholders. Preserve the pinned builder's ordering.
- Reject disabled flash-loan reserves, insufficient liquidity, unsupported mint/program combinations and stale reserve state.

Compute the borrow index only after the complete instruction list is finalized. Never hard-code it: compute the position after compute-budget, setup, memo and other pre-borrow instructions are inserted.

## DLMM route mechanics

DLMM is a discrete bin-liquidity market, not a single constant-product curve. Quote from the active bin in the correct direction, traverse all required bin arrays and include bitmap-extension data whenever the path crosses the base bitmap boundary.

Use Meteora's official Rust commons library as the reference:
- quote_exact_in and quote_exact_out
- bin-array PDA helpers
- Token-2022 transfer-fee helpers
- generated account and instruction types

Pin the library and IDL to one immutable Git revision. Differential-test any custom optimized quote against the pinned Rust implementation, TypeScript SDK and executable fixtures.

For a two-pool A→B→A cycle:
B_out = Q1(A_in, S1)
A_gross = Q2(B_out, S2)

Both quotes must use one coherent immutable snapshot. A prebuilt second swap has a fixed input; it does not automatically consume the actual first-leg output. Either size leg two from a conservative guaranteed output and value residual B separately, or use a minimal audited on-chain executor that reads the actual token-account delta and passes it to leg two. Never allow existing wallet inventory to subsidize a losing route silently.

## Exact economic accounting

For each mint, retain raw integer deltas. Never add raw units from different mints.

Cycle token P&L:
P_token = post_route_balance - pre_route_balance - actual repayment debit

Actual repayment debit includes principal plus flash fee. Track intermediate-token residuals separately.

Economic P&L:
P_econ = conservative_value(P_token) - base_fee - priority_fee - Jito_tip - rent_or_setup_costs - other_execution_costs

Priority fee:
ceil(requested_CU_limit * micro_lamports_per_CU / 1,000,000)

The requested CU limit determines the priority fee, not consumed CU. Consumed CU is a resource metric.

Ledger treatment:
- KLend flash fee: derive from live reserve fixed-point configuration and exact program rounding; separate protocol/referrer allocation.
- DLMM trade fee: base plus volatility-dependent variable fee; apply once per fill.
- DLMM protocol/LP/host shares: allocations inside the trade fee, not separate extra trader fees.
- Token-2022 transfer fee: separate per-transfer debit/withheld/net credit; include epoch, cap, rounding and transfer-hook accounts.
- Solana base fee: paid by fee payer, including processed failures.
- Priority fee: requested CU limit times CU price.
- Jito tip: separate from Solana priority fee and protocol fees.
- ATA rent: distinguish refundable account funding from actual transaction expense.

Never subtract a fee twice if the exact protocol quote already returns net output after that fee.

## Sizing and optimization

Objective for loan size x:
Pi(x) = value(cycle_quote(x) - x - flash_fee(x)) - network_cost(x) - tip(x) - risk_buffer(x)

DLMM quotes are piecewise and discontinuous at bin and array boundaries. Do not use one smooth gradient/Newton optimization over the entire route.

Recommended deterministic integer search:
1. Upper-bound x by live KLend liquidity, route depth, account/CU constraints and risk caps.
2. Derive breakpoints from cumulative bin capacity, bin-array transitions and downstream input thresholds.
3. Evaluate both sides of each breakpoint using exact-in quotes.
4. Coarse sample valid intervals, then refine around best candidates using raw integer units.
5. Use binary search for exact-out only after verifying monotonicity for the specific quote and transfer-fee configuration.
6. Reject partial fills unless the executor explicitly handles them.
7. Select maximum conservative net P&L, not maximum gross output.

Negative-log marginal-rate graph:
w(edge) = -ln(marginal_rate)
A negative cycle is only a candidate signal. Bellman-Ford ignores finite depth, nonlinear fees, transfer fees, flash fees and transaction costs. Always re-quote exact amounts before execution.

## Rust libraries and workspace

Use one compatible Solana SDK family and pin exact versions in Cargo.lock.

- Kamino: klend-interface for reserve decoding and flash borrow/repay builders.
- Meteora: official DLMM commons Rust library from the pinned dlmm-sdk revision.
- Async: tokio.
- WebSocket: tokio-tungstenite or Solana Pubsub client; choose one stack at the boundary.
- Serialization: serde, serde_json, borsh where protocol ABI requires it.
- Snapshot publication: Arc, arc-swap; bounded crossbeam-channel where sync handoff is needed.
- Observability: tracing, tracing-subscriber, metrics.
- Errors: thiserror, anyhow at process boundaries.
- Property tests: proptest.
- Local execution tests: LiteSVM and official program test harnesses.
- Optional maps: benchmark hashbrown/ahash against std before adopting.

Executable amounts, fees and quote math must use checked u64/u128, protocol fixed-point types and explicit integer rounding. No floating-point token arithmetic.

Suggested modules:
- arb-domain: amount, mint, pool, route, slot, fees, profit
- arb-ingestion: ws, subscriptions, reconnect, decoder, account_store
- arb-snapshot: builder, immutable_snapshot, consistency, version_index
- arb-protocols/kamino: reserve, flash_loan, accounts, instructions
- arb-protocols/meteora_dlmm: pair, bin_array, bitmap, quote, swap_accounts
- arb-protocols/raydium_clmm: pool, tick_array, bitmap_extension, quote
- arb-protocols/raydium_cpmm: pool, quote, fees
- arb-quote: exact_in, exact_out, fee_model, token_2022
- arb-routing: graph, cycle_search, route_cache, dependency_index
- arb-optimizer: bounds, breakpoints, integer_search, objective
- arb-ledger: token_ledger, network_costs, flash_fee, reconciliation
- arb-execution: planner, instruction_order, lookup_tables, compute_budget, compile, simulate, submit
- arb-risk: limits, staleness, profit_floor, kill_switch
- arb-telemetry: metrics, tracing, latency_histogram
- arb-service: main, supervisor, workers, config

## Transaction and HFT architecture

Compile a v0 transaction initially; use ALTs only for eligible stable accounts and verify every resolved address. Keep Jito tip account static, not ALT-loaded. Measure final message size, accounts, CU and all remaining accounts after assembly. Simulate the exact compiled message.

Keep ingestion WebSocket-only per project constraint. HTTP RPC is for bootstrap/recovery reads, not repeated polling in the quote hot path. Store owner, slot, write-version when available, data hash, receive time and decode status. Publish immutable snapshots and invalidate on missing accounts, owner mismatch, stale state, rollback or unbounded slot skew. Never mix account versions from unrelated slots.

The hot path must not contain discovery HTTP calls, broad scans, REST inventory fetches or research. Re-evaluate only routes dependent on changed accounts; coalesce bursts without losing the newest update. Measure p50/p95/p99 receive→decode, snapshot→quote, quote→plan, plan→simulate, submit→land and opportunity age.

## Test gates

1. Unit-test borrow/repay bytes, account metas and dynamic borrow index.
2. Test disabled reserve, insufficient liquidity, wrong reserve/mint and wrong repay index.
3. Differential-test DLMM exact-in/out and all fee fields.
4. Test empty-bin gaps, direction, active-bin boundary, bitmap extension traversal, limit orders and Token-2022 fees/hooks.
5. Build a synthetic A→B→A test where exact repay succeeds and underfunding fails atomically.
6. Simulate the exact compiled transaction with all accounts and ALTs.
7. Reconcile quote, simulation and execution token deltas with no fee double-counting.
8. Devnet test only with a funded disposable wallet and a reserve with verified flash-loan liquidity.
9. Shadow mode and repeated evidence before any mainnet execution.

## Not yet done

No Kamino→DLMM flash-loan transaction was simulated or executed in this session. The prior disposable Devnet wallet was unfunded and a suitable live reserve/route has not been proven. The SOLANA-HFT source directory is outside the current Desktop Commander permitted paths, so no source files in that repository were modified. This document is an implementation blueprint, not a merged code change or profitability claim.

## Sources

- https://kamino.com/docs/build/developers/borrow/operations/advanced-concepts/flash-loans
- https://docs.kamino.com/build/resources/program-addresses
- https://raw.githubusercontent.com/Kamino-Finance/klend/master/libs/klend-interface/src/helpers/flash.rs
- https://github.com/Kamino-Finance/klend/blob/master/programs/klend/src/lib.rs
- https://docs.meteora.ag/developer-guides/dlmm
- https://docs.meteora.ag/core-products/dlmm/formulas
- https://docs.meteora.ag/developer-guides/dlmm/rust-integration/library
- https://github.com/MeteoraAg/dlmm-sdk/blob/main/commons/src/quote.rs
- https://solana.com/docs/core/transactions
- https://solana.com/docs/core/fees/fee-structure
- https://solana.com/developers/cookbook/transactions/optimize-compute
- https://docs.jito.wtf/lowlatencytxnsend
- https://solana.com/docs/tools/litesvm


## Existing SOLANA-HFT implementation status — 2026-12-11

This is a protocol design reference, not a request to duplicate the existing code. The current repository already implements the Kamino adapter, flash borrow/repay composer, strategy sizing and executor. See [the source-level integration audit](SOLANA-HFT-FLASH-LOAN-INTEGRATION-AUDIT.md) for the exact current workspace, pinned revisions, source paths, test evidence and historical finalized Devnet transaction. Repository-specific transaction sealing is Transaction v1 on the primary path; do not blindly apply the generic v0+ALT suggestion above. The optional gRPC feature remains disabled by default to preserve the WebSocket-only requirement.
