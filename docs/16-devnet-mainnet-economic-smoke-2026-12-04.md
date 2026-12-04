# SOLANA-HFT — Devnet / Mainnet Economic Smoke Report

**Date:** 2026-12-04  
**Original local branch:** `feat/devnet-env-smoke-2026-12-04`  
**Baseline HEAD:** `0b30fe4`  
**Execution mode:** read-only; no transaction signing, simulation, bundle submission, or live swap execution.

## 1. Safety and environment

A dedicated local-only `.env.solana-hft` was created and verified ignored by Git. It contains only transport and safety configuration:

- `APP_MODE=read-only`
- `SOLANA_CLUSTER=devnet`
- Devnet HTTP RPC and WebSocket endpoints
- `SIGNER_BACKEND=disabled`
- `ENABLE_LIVE_SUBMIT=false`
- `JITO_BUNDLE_ENABLED=false`
- No private key or keypair path configured

The existing root `.env` was not copied, printed, or modified. In the current scanner implementation, `SOLANA_CLUSTER=devnet` selects a separate Devnet configuration and program-ID set. `SCAN_DEVNET_SMOKE_ONLY=1` runs only the HTTP snapshot + WebSocket Clock/slot smoke and exits before DEX inventory or route discovery. Mainnet discovery uses the Mainnet program IDs and inventory path. The standalone `devnet_ws_smoke` example is an even smaller transport-only check.

## 2. Devnet transport test

The Rust `devnet_ws_smoke` example connected to `wss://api.devnet.solana.com`, subscribed to slot changes and the Clock sysvar, and received:

- WebSocket connection event: success
- Slot notifications: 2
- Account notifications: 1
- Last observed slot: `529320418`
- Account notification slot: `529320416`

A separate HTTP health/slot probe returned `getHealth=ok` and a confirmed slot. This proves Devnet RPC/WebSocket transport and account subscription delivery; it does **not** prove DEX program availability, flash-loan execution, or swap profitability on Devnet.

## 3. Mainnet read-only discovery and exact-quote sample

Mainnet primary RPC health returned `ok` in approximately **1,058 ms**. `getRecentPrioritizationFees` returned 150 samples; p50, p75, p90, and maximum were all 0 lamports at the time of this sample (approximately **544 ms** request time). This is a point-in-time sample, not a future fee guarantee.

The inventory run was deliberately capped at two pages per DEX API to keep the test bounded. It is not an exhaustive market scan:

| Source | Loaded accounts/pools |
|---|---:|
| Meteora DLMM | 2,000 |
| Raydium CLMM | 258 |
| Raydium CPMM | 70 |
| **Unique pool total** | **2,328** |
| Kamino markets queried | 52 |
| Kamino reserve accounts discovered | 299 |
| Active/loanable reserve mints after on-chain filtering | 128 |
| Inactive/disabled reserve mints | 58 |
| Decode failures / missing reserve accounts | 0 / 0 |

The limited inventory produced **514 two-pool candidate routes**. The exact-quote limit was six routes. Results:

- `quote_rejected`: 2 routes; optimizer found no feasible loan size (0 evaluated, 128 / 126 infeasible sizes).
- `no_positive_size_after_modeled_costs`: 4 routes.
- Positive candidates: **0**.
- Positive candidates with incomplete modeled costs: **0**.

For the four non-positive SOL routes, the optimizer fell back to a minimum-sized 2-lamport test amount. Reported gross profit after repayment was between -2 and -3 lamports; the flash-loan fee diagnostic was 1 lamport; modeled network fee was 5,000 lamports; priority fee and Jito tip were set to 0 for this direct-RPC test. Resulting modeled net was **-5,002 to -5,003 lamports**. These 2-lamport route sizes are not economically meaningful trades and must not be extrapolated to 1 SOL or larger sizes.

The Mainnet WebSocket connected and subscribed to 36 quote-dependency accounts. During the 20-second observation window it received **0 account-change notifications**; the reported head slot advanced and six route evaluations/refreshes were recorded. This confirms connection/subscription setup, but it does **not** yet prove that pool-account updates trigger repeated route repricing under load. No subscription-cap overflow occurred.

The full bounded scan took approximately **37 seconds wall-clock**, including process startup, on-chain reserve filtering, route construction, exact-quote attempts, and the 20-second WebSocket observation. This is not transaction-inclusion latency.

## 4. Accounting model and break-even

The accounting boundary used for the route result is:

`net_profit = output_after_swaps - flash_loan_repayment - external_network_costs`

DEX swap fees and Token-2022 transfer fees must be reflected by the exact quote/output path. The flash-loan fee is included in the repayment amount; it must not be subtracted a second time. External costs are converted to the loan asset using a conservative, explicit conversion rate and rounded against the trader.

For one transaction signature, Solana's current base fee is 5,000 lamports. The observed priority-fee sample was zero; the scanner used zero Jito tip because this run used direct RPC and did not submit a Jito bundle. Thus, for this test configuration:

- Base fee: 5,000 lamports = 0.000005 SOL
- Priority fee: 0 lamports (observed sample only)
- Jito tip: 0 lamports (no bundle path tested)
- Minimum gross surplus needed just to break even on network fee: **5,000 lamports**, before any desired retained-profit floor and any non-network costs not already embedded in repayment/quotes.

Using an indicative SOL price of **$69.20** on 2026-12-04, 5,000 lamports is approximately **$0.000346**. The sample modeled losses of 5,002–5,003 lamports are approximately $0.000346–$0.000347, but again this is a minimum-size diagnostic and not a representative trade P&L.

Formula for a target retained profit `T`:

`required_gross_surplus >= base_fee + priority_fee + Jito_tip + T`

Add any external costs not already represented in the exact swap output or flash-loan repayment. Do not double-count DEX or flash-loan fees.

**Realized P&L for this test: 0** — no transaction was signed or sent. The modeled route values above are estimates from exact-quote evaluation, not realized profit or loss.

## 5. Validation

- `cargo check --locked -p bot --example devnet_ws_smoke --example scan_multi`: passed.
- Targeted tests for `arb-math`, `arb-strategy`, `arb-tx`, `arb-kamino-klend`, `arb-damm-v2`, and `arb-raydium`: **191 passed, 0 failed** across 17 test binaries (including empty doc-test groups).
- `cargo fmt --all -- --check`: passed.
- `git diff --check`: passed.
- Devnet smoke path: `scan_multi` has a dedicated `SCAN_DEVNET_SMOKE_ONLY=1` mode; the standalone `devnet_ws_smoke` example validates direct WebSocket slot/account notifications.
- Linker emitted OpenSSL `LNK4099` missing-PDB warnings; these did not prevent the examples/tests from building or running.

## 6. Remaining blockers before a trading-readiness claim

1. Remove the two-page inventory cap and prove full pagination/coverage for Meteora and Raydium.
2. Extend Mainnet WebSocket soak and demonstrate account-change notifications for subscribed pool/vault/bin/tick/oracle/reserve dependencies, followed by measured route re-evaluations.
3. Validate dynamic-fee and exact-in quote parity against Raydium SDK V2 and Meteora SDK on the same account snapshot.
4. Build the complete flash-loan + swap + swap transaction and run `simulateTransaction` against a supported funded Devnet setup; the current smoke test does not do this.
5. Verify transaction size, compute budget, priority fee, Jito tip, and failure-fee accounting on the final compiled transaction.
6. Add measured p50/p95/p99 timings for discovery, snapshot fetch, quote, transaction build, simulation, and submission/landing before making an HFT latency claim.

**Conclusion:** Devnet transport is proven. Mainnet pool discovery, Kamino reserve filtering, bounded route generation, and exact-quote accounting are exercised in read-only mode. No profitable route was found in the six-route sample, and there is no evidence yet of a completed flash-loan swap or a live executable arbitrage. Keep signer, live submission, and Jito bundles disabled.

## 7. Beginner explanation: what these tests prove

Think of the bot as a delivery system with three separate questions:

1. **Can it connect?** The HTTP RPC check is like calling the Solana help desk. getHealth and getSlot confirm the endpoint answers.
2. **Can it receive live changes?** WebSocket subscriptions are like turning on notifications. Slot updates prove the connection is alive; the Clock account update proves an account subscription delivered data. AccountBatch means several account updates may be grouped together for efficiency; the individual updates and their order are still preserved.
3. **Can it make a profitable trade?** This is a different, much harder test. It requires real pool state, exact quotes, a funded payer and token accounts, a built flash-loan + swap + swap transaction, and simulateTransaction. A successful connection does not prove any of those steps.

**Why the scanner has two Devnet modes:** SCAN_DEVNET_SMOKE_ONLY=1 tests the network plumbing and exits safely. Turning it off enables Devnet inventory/route diagnostics, but those results still need supported program deployments, valid accounts, exact quote checks, and simulation before they mean anything about execution.

**What profit means:** gross is what the two swaps produce after the flash-loan repayment. 
et is gross minus external network costs (base fee, priority fee and Jito tip converted into the loan token). DEX fees and the flash-loan fee must not be subtracted twice if they are already included in exact output and repayment. This run sent no transaction, so realized profit is exactly zero.
