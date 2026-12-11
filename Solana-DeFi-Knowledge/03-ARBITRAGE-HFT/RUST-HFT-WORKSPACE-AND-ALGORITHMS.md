# Rust HFT Algorithms, Math and Workspace

**Date:** 2026-12-11

## 1. Runtime planes

Data plane: WebSocket subscriptions, reconnect manager, account decoding/versioning, same-slot immutable snapshots and dependency indexing.

Decision plane: candidate cycles, exact quote composition, reserve eligibility, integer amount optimization, fee ledger and risk gates.

Execution plane: account resolution, borrow/swap/repay instruction assembly, LUT selection, compute budget, exact-message simulation, submit and reconciliation.

Discovery and strategy search stay off-chain. The transaction contains only instructions needed to enforce the selected route.

## 2. Algorithms

### Incremental graph search

Represent each pool direction as an edge from input mint to output mint. Store marginal rate, depth estimate, fee model and account dependencies. When an account changes, invalidate only dependent pools/routes. Begin with two-leg cycles; add three-leg cycles only after measuring account/CU/latency costs.

Negative-log screening:
w(edge) = -ln(marginal_rate)
A negative cycle is a theoretical marginal-price candidate. Bellman-Ford does not account for finite depth, nonlinear fees, transfer fees, flash fees or transaction costs. Never execute from this signal alone.

### Exact quote composition

For input x:
x_next = Q_i(x, immutable_snapshot)

Every leg must use one coherent snapshot and preserve raw integer amounts and protocol rounding. Missing required state returns IncompleteState, not zero liquidity.

### Amount optimization

Pi(x) = value(cycle_quote(x) - x - flash_fee(x)) - network_cost(x) - tip(x) - risk_buffer(x)

DLMM quote curves are piecewise because fills cross discrete bins and fees may vary with volatility. Generate candidate breakpoints from cumulative bin liquidity, bin-array transitions, reserve capacity and downstream input thresholds. Evaluate both sides of each discontinuity. Coarse sample each valid interval, then refine using integer raw units. Use binary search for exact-out only after proving monotonicity for the relevant pool and token-extension mode. Do not apply a smooth Newton/gradient method globally across bin boundaries.

### Conservative decision score

Score(x) = quoted_profit(x) - lambda_state * state_risk - lambda_latency * latency_risk - lambda_fill * fill_risk

Risk penalties are internal estimates, not protocol fees. Calibrate from observed stale-state failures, quote-to-land slippage and failed routes. Keep hard risk limits separate from this score.

## 3. Core equations

Priority fee:
ceil(requested_CU_limit * micro_lamports_per_CU / 1,000,000)

Flash repayment:
principal + flash_fee(live_reserve_config, principal)

Token-2022:
net_credit = gross_transfer - transfer_fee(mint_config, epoch, gross_transfer)

For each mint:
delta_m = post_balance_m - pre_balance_m

Convert raw token deltas into a common numeraire only after accounting per mint. Never add raw units of different mints. Do not subtract a fee twice if the exact quote already includes it.

## 4. Rust library recommendations

Pin exact compatible versions and one coherent Solana SDK family in Cargo.lock:
- klend-interface: Kamino reserve decode and flash borrow/repay construction.
- Meteora official DLMM commons Rust library from pinned dlmm-sdk revision.
- tokio: async runtime.
- tokio-tungstenite or Solana Pubsub client: WebSocket transport; choose one boundary stack.
- serde, serde_json, borsh: serialization and protocol layouts.
- Arc, arc-swap, bounded crossbeam-channel: immutable snapshot publication and handoff.
- tracing, tracing-subscriber, metrics: observability.
- thiserror; anyhow only at process boundaries.
- proptest: property tests.
- LiteSVM and official program test harnesses: local execution tests.
- hashbrown/ahash only after benchmark against std collections.

Use checked u64/u128, fixed-point protocol types and explicit integer rounding for executable arithmetic. No floating-point token/fee calculations.

## 5. Recommended modules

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

## 6. Anti-patterns

Spot-price-only detection; float arithmetic for token amounts; missing bin array treated as empty; mixed slots; HTTP polling in hot path; assuming second leg consumes actual first-leg output; subtracting protocol/LP/host shares as extra fees; omitting or double-counting Token-2022; omitting flash/priority/tip costs; guessed CU limit; silent account truncation; adding gRPC against the explicit WebSocket-only constraint.

## 7. Release gates

Differential quote tests; fee ledger reconciliation; same-slot snapshot tests including WebSocket bursts and rollback; full-message simulation with all accounts/LUTs; Devnet borrow/swap/repay with funded disposable wallet and verified reserve; repeated execution evidence before mainnet enablement.


## Repository-specific override — 2026-12-11

The generic module tree above is a conceptual decomposition, not the existing SOLANA-HFT file tree. The actual repository already has 15 arb-* crates plus apps/bot. Use the exact workspace member list and ownership map in [SOLANA-HFT existing integration audit](SOLANA-HFT-FLASH-LOAN-INTEGRATION-AUDIT.md). Do not create duplicate arb-quote / arb-routing / arb-optimizer / arb-flashloan-* crates. The current flash transaction path uses the repository's Transaction v1 composer; the v0+ALT helpers must not be assumed to be an automatic fallback for every live route.
