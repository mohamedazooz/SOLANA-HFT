# SOLANA-HFT Existing Kamino Flash-Loan Integration Audit

**Audit date:** 2026-12-11  
**Repository:** https://github.com/mohamedazooz/SOLANA-HFT  
**Audited main commit:** de144c3910f717abd3868b7c38262cc5e6c503ae  
**Result:** Kamino flash-loan execution is already implemented in the current main tree. Do not create duplicate flash-loan crates or a second quote engine.

## 1. Executive result

I inspected the actual repository source and current-main documentation. The existing code already contains:
- A Kamino KLend reserve adapter.
- Exact flash origination-fee math.
- Two-pool and multi-hop atomic flash transaction composers.
- A route graph and bounded loan-size optimizer.
- DLMM and Raydium adapters.
- An executor that simulates, risk-admits, seals, signs and submits only after policy gates.
- A historical finalized Devnet transaction containing Kamino FlashBorrow → two Meteora DLMM swaps → Kamino FlashRepay.

Therefore, the correct next step is **integration verification and gap closure**, not re-scaffolding the flash-loan feature.

## 2. Actual workspace — do not duplicate it

The current Cargo workspace members are:

| Existing crate / app | Actual ownership |
|---|---|
| arb-types | Shared amounts, snapshots, protocol quote/plan and fee-ledger types |
| arb-errors | Typed protocol, math, transaction, simulation and risk errors |
| arb-math | Checked integer/fixed-point math and U256 helpers |
| arb-config | Config, endpoint selection, risk policy and fail-closed live gates |
| arb-provider | HTTP RPC transport, pooled connections and provider failover |
| arb-ingestion | WebSocket account feed, pipeline, dedupe and optional-source normalization |
| arb-state | Account store, slot/fork coherence and snapshot construction |
| arb-protocol-interface | DexAdapter and FlashLoanSource interfaces; multi-DEX routing |
| arb-meteora-dlmm | Meteora DLMM decode, quote, bin traversal, bitmap extension and swap instructions |
| arb-damm-v2 | Meteora DAMM v2 adapter |
| arb-raydium | Raydium CPMM and CLMM adapters |
| arb-kamino-klend | Kamino reserve decode, flash fee parity and borrow/repay instruction builder |
| arb-strategy | Route graph, quote chaining, sizing, economics, risk and final-leg limits |
| arb-tx | Atomic transaction composition, instruction-index binding and transaction sealing |
| arb-executor | Simulation, CU measurement, admission, signing policy and submission |
| apps/bot | Continuous bot, scanner, lifecycle, transports, signer boundary and reconciliation |

Do not add new crates such as arb-quote, arb-routing, arb-optimizer, arb-flashloan-interface or arb-flashloan-kamino: current repo documentation says these names are not workspace members and their responsibilities already live in the crates above.

## 3. Existing source pins

- Kamino klend-interface: Git revision 686913ee421e0c5f3dc44c4c8344461ee0e4fb89.
- Meteora DLMM commons: Git revision 1532e540db41ac405dbf4c5bb2ddfceaa1f98ff1.
- Kamino adapter manifest: crates/arb-kamino-klend/Cargo.toml.
- Meteora adapter manifest: crates/arb-meteora-dlmm/Cargo.toml.
- Flash composer: crates/arb-tx/src/lib.rs.
- Strategy and sizing: crates/arb-strategy/src/.
- Runtime engine: crates/arb-executor/src/engine.rs.
- Live scanner: apps/bot/src/scanner/scan_multi/.
- Historical execution report: docs/reports/DEVNET-EXECUTION-REPORT-2026-12-06.md.

The protocol adapters do not own HTTP/WebSocket clients. Network I/O remains in the bot/provider/ingestion layers.

## 4. Existing flash-loan contract

### Reserve eligibility

The Kamino adapter rejects a reserve unless:
- The account owner matches the pinned KLend program.
- The Anchor/KLend Reserve discriminator and layout decode successfully.
- Reserve status is Active.
- flash_loan_fee_sf is not u64::MAX (disabled sentinel).
- The reserve is not in emergency mode.
- Available liquidity covers the requested principal.
- The principal is positive.

### Fee arithmetic

The code mirrors the pinned KLend exclusive origination-fee path with U68F60 fixed-point arithmetic:
- flash_loan_fee_sf == u64::MAX means disabled.
- A zero fee or zero amount follows the explicit zero-fee branch.
- Otherwise fee is rounded half-away-from-zero and floored at one raw unit.
- fee >= principal is rejected as BorrowTooSmall.
- The sizing fraction is advisory; exact fee calculation remains authoritative.

Do not replace this with floating point or a generic percentage.

### Atomic instruction order

The current composer builds:
1. Optional provider/Jito tip transfer.
2. Kamino FlashBorrowReserveLiquidity.
3. Swap 0 through Swap N-1.
4. Kamino FlashRepayReserveLiquidity.

The borrow index is the position in the final top-level instruction vector. If the tip transfer is present before borrow, the borrow index is 1; without a preceding instruction it is 0. The repay references that exact index. Never hard-code the index outside the final composer.

The current documentation says the 2-pool composer and multi-hop composer (2..=6 pools) exist. Hop outputs are chained into the next hop's input token account. Both instructions are built from reserve/lending-market/mint account digests; drift against the quote's provenance is rejected. Referrer accounts are omitted in the documented no-referrer fee path.

### Final-output guard

The final swap floor is stronger than merely covering principal. The strategy helper required_final_leg_output accounts for:
- Total repayment (principal + origination fee).
- External costs converted into the loan-mint denomination.
- Minimum required net profit.

A dedicated test is named final_swap_floor_covers_repayment_costs_and_minimum_net_profit. The gate also checks the fee ledger and plan consistency.

## 5. Existing DLMM route and optimizer

The current engine uses the pinned Meteora commons quote path and a same-snapshot adapter. DLMM quote requirements include the active LbPair, directionally required BinArrays, bitmap extension when traversal requires it, current clock/fee state and mint account semantics. Missing required accounts are rejected, not treated as zero liquidity.

The current strategy has:
- Directed pool/mint route graph.
- 2-pool and multi-hop route evaluation.
- Exact sequential quote chaining.
- Bounded candidate sizing and exact re-evaluation.
- A single-bin analytic warm start for a specific mechanism/orientation.
- Risk gates for stale state, slot coherence, exposure, costs, priority fee and tip.

### Closed-form single-bin model

For CPMM reserves Xa, Ya and fee fa, then one DLMM bin at price Pb with fee fb, and flash-fee fraction ffl:

dx = Xa * Δ * (1-fa) / (Ya + Δ*(1-fa))

Yout = dx * Pb * (1-fb)

Profit(Δ) = Yout - Δ*(1+ffl) - C

The continuous optimum inside that single-bin model is:

Δ_unc = (sqrt(Xa*Ya*Pb*(1-fa)*(1-fb)/(1+ffl)) - Ya)/(1-fa)

If Bin liquidity supports only Bin_in, cap the loan:

Δ_drain = Bin_in*Ya / ((1-fa)*(Xa-Bin_in))

Δ_final = min(Δ_unc, Δ_drain)

This formula is valid only for the CPMM × single-bin orientation documented in docs/11-single-bin-flash-loan-sizing.md. It is an advisory warm start, not an executable quote. The final size must be checked by the exact quote engine. It is not valid as a general closed form for multi-bin DLMM, CLMM or arbitrary multi-hop routes.

For multi-bin routes, the quote curve is piecewise across bin boundaries and dynamic fees. Use the repository's bounded integer search and exact protocol quotes; do not apply one global smooth Newton optimizer.

## 6. Verified historical Devnet transaction

The public Solana Explorer page and the repository report identify this finalized Devnet transaction:

- Signature: 7Xj8vPGnBxoDw4DJaT1qqqhRFTs1r9wkVpmZ4w9wwDozs49ifmpJXpNHNBFP7CvzXa41ttpwhrmGg7wdajCyuNA
- Slot: 530093245
- Result: finalized, err=None.
- Instructions: Kamino FlashBorrow → Meteora DLMM Swap → Meteora DLMM Swap → Kamino FlashRepay.
- Borrow instruction index in repay: 0.
- Principal: 16,384 lamports (0.000016384 SOL) of WSOL.
- Gross WSOL ATA delta: +3,663,935 lamports.
- Actual network cost: 705,000 lamports (5,000 base + 700,000 priority).
- Net WSOL ATA delta reported by the transaction report: +2,958,935 lamports.
- Instruction CU breakdown totals 127,260 CU.

This is real Devnet execution evidence for one tiny two-DLMM-pool cycle using Kamino flash borrow and repay. It is **not** evidence of mainnet profitability, repeatability, large-size capacity, or production landing rate. The intermediate mint and pools are Devnet state. Do not extrapolate its raw token edge into USD or a production return.

Explorer: https://explorer.solana.com/tx/7Xj8vPGnBxoDw4DJaT1qqqhRFTs1r9wkVpmZ4w9wwDozs49ifmpJXpNHNBFP7CvzXa41ttpwhrmGg7wdajCyuNA?cluster=devnet

## 7. Test evidence and branch status

### Current main documentation

docs/TESTING_AND_VALIDATION.md records:
- cargo fmt --all -- --check: pass.
- cargo clippy --workspace --all-targets --all-features --locked -- -D warnings: pass.
- cargo test --workspace --all-features --locked: 466 passed, 0 failed, 0 ignored.
- Devnet read-only WebSocket smoke: connected, slot and account updates received.
- Kamino fee fixtures: 9.
- DLMM fixtures: 35.
- Strategy unit + composition tests: 95.
- Transaction builder unit + composition tests: 31.
- Historical Devnet flash-loan proof is archived separately.

### Later open PR #55

PR #55 (fix/p0-live-execution-safety) is OPEN, not merged. Its description reports 542 passed, fmt clean and clippy clean on the PR head. Do not report those 542 as tests of current main until the PR is merged and main CI reruns.

Current main commit audited: de144c3910f717abd3868b7c38262cc5e6c503ae. Main's latest listed Transaction Compatibility workflow run succeeded; the commit status endpoint itself returned pending/no statuses. Check the actual workflow list before relying on CI state.

## 8. Important unresolved production gates

The repository's own production-gates and dynamic-engine audit documents mark these incomplete or partial:
- Full live parity against official Meteora/Raydium SDKs across every supported pool/mint/Token-2022 combination.
- Live mainnet multi-bin depth and optimizer parity; fixture tests do not establish this.
- Full Token-2022 transfer-hook support; unsupported extensions should remain fail-closed.
- WebSocket provider fault-injection and reconnect/rebuild soak.
- Mainnet shadow soak comparing predicted and realized P&L.
- Independent security review.
- Human approval for any live canary/production execution.
- Transaction v1 runtime/provider compatibility and real landing proof for the deployed path.
- Jito/BAM DBI allowlisting, region, live landing and status reconciliation.

The current live path uses Transaction v1 with 4,096-byte and 64-inline-address constraints and no ALT in the v1 message. V0+ALT helpers exist in the transaction crate, but do not assume every multi-hop route automatically falls back to V0+ALT. Verify the exact engine selection path and route-account cap before enabling routes with large account sets.

## 9. WebSocket-only policy

The default bot feature set is empty. Yellowstone gRPC is optional behind the geyser feature. The repository's knowledge README says production ingestion is JSON-RPC WebSocket and gRPC/ShredStream/TxStream are future options. Keep the default build and runtime WSS-only unless the user explicitly changes the constraint. Do not enable cargo build -p bot --features geyser as part of the default pipeline.

## 10. Senior implementation conclusion

The flash-loan execution feature is already integrated and has a finalized Devnet proof. The next engineering work should not duplicate it. Prioritize:
1. Prove current scanner/discovery coverage and RPC provider compatibility.
2. Run exact DLMM quote → compose → simulate on the current main commit with a freshly rebuilt same-slot snapshot.
3. Repeat the Devnet flash-loan cycle with larger controlled sizes and reconcile reserve fee, all token deltas, base/priority fees and tips.
4. Run multi-bin, bitmap-extension and Token-2022 matrices.
5. Run mainnet shadow mode only; no live submission until production gates are closed.

## Source map

- https://github.com/mohamedazooz/SOLANA-HFT/blob/de144c3910f717abd3868b7c38262cc5e6c503ae/docs/FLASH_LOAN_EXECUTION.md
- https://github.com/mohamedazooz/SOLANA-HFT/blob/de144c3910f717abd3868b7c38262cc5e6c503ae/docs/TESTING_AND_VALIDATION.md
- https://github.com/mohamedazooz/SOLANA-HFT/blob/de144c3910f717abd3868b7c38262cc5e6c503ae/docs/DYNAMIC_ENGINE_AUDIT.md
- https://github.com/mohamedazooz/SOLANA-HFT/blob/de144c3910f717abd3868b7c38262cc5e6c503ae/docs/MATHEMATICAL_VALIDATION.md
- https://github.com/mohamedazooz/SOLANA-HFT/blob/de144c3910f717abd3868b7c38262cc5e6c503ae/docs/11-single-bin-flash-loan-sizing.md
- https://github.com/mohamedazooz/SOLANA-HFT/blob/de144c3910f717abd3868b7c38262cc5e6c503ae/crates/arb-tx/src/lib.rs
- https://github.com/mohamedazooz/SOLANA-HFT/blob/de144c3910f717abd3868b7c38262cc5e6c503ae/crates/arb-kamino-klend/src/lib.rs
- https://github.com/mohamedazooz/SOLANA-HFT/blob/de144c3910f717abd3868b7c38262cc5e6c503ae/apps/bot/src/scanner/scan_multi/discovery.rs


### Implementation-specific caveat for the closed-form hint

In the current SOLANA-HFT implementation, the single-bin depth profiles do not include pool trade fees. The analytic warm-start therefore uses f_a = 0 and f_b = 0 (as documented in docs/11-single-bin-flash-loan-sizing.md); it may read the live Kamino flash-fee fraction, but it is still only a sizing hint. The exact evaluate_loop quote path must calculate the live DLMM/Raydium pool fees, dynamic fee, Token-2022 transfer fees and output rounding before selecting an executable size. Never treat Δ*_final from the hint as a final quote.
