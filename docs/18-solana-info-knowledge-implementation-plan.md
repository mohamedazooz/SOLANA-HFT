# Solana Info → SOLANA-HFT: Knowledge-Driven Implementation Plan

**Target repository:** `mohamedazooz/SOLANA-HFT`  
**Reference repository:** `mohamedazooz/solana-info`  
**Baseline branch:** `main`  
**Baseline commit reviewed:** `03c5fb94cd74e3abd3eda443920eb7e8657eba98`  
**Reference commit reviewed:** `9226d41e98b15421129184dc7956f48fd50c42dd`  
**Plan status:** implementation plan only. No trading code or live-execution configuration is changed by this document.

## 1. Objective and governing rule

Use `solana-info` as the primary knowledge/evidence source and apply its protocol math, function contracts, account requirements and fee semantics to the existing Rust implementation in `SOLANA-HFT`.

The goal is not to copy every formula into the bot. The goal is to ensure that every executable quote and transaction path in SOLANA-HFT is:
1. traceable to the matching official protocol source, IDL or pinned SDK;
2. implemented once in the correct protocol adapter;
3. expressed in explicit raw units and fixed-point scales;
4. correct about fee placement, rounding, overflow and account dependencies;
5. differentially tested against the reference implementation or official SDK;
6. consumed by the strategy, transaction and accounting layers without duplicating or subtracting costs twice.

**Authority hierarchy:** deployed program behavior and pinned official source/SDK > captured IDL and official docs > `solana-info` synthesis > derived engineering models. If these disagree, stop and resolve the version/source mismatch. Never silently prefer a prose formula over executable source.

## 2. What exists in SOLANA-HFT today

The reviewed `main` tree contains 651 tracked blobs and a modular Rust workspace. The following are confirmed by the repository tree and inspected source files.

| Concern | Existing location | Current evidence / role |
|---|---|---|
| Workspace and crate boundaries | `Cargo.toml` | Separate types, math, protocol adapters, strategy, transaction and executor crates |
| Common integer math | `crates/arb-math/src/lib.rs` | Shared checked arithmetic |
| Common protocol contract | `crates/arb-protocol-interface/src/lib.rs` | Adapter and normalized quote boundary |
| Meteora DLMM | `crates/arb-meteora-dlmm/src/lib.rs` | Uses pinned official `commons` quote path; pure snapshot input; validates state and quote/build provenance; Token-2022 support has explicit hook restrictions |
| Meteora DAMM v2 | `crates/arb-damm-v2/src/{fees,state,swap_math,u256}.rs` | Local integer implementation, fixed-offset state decoding and fee scheduler/dynamic-fee pipeline |
| Raydium CPMM / CLMM | `crates/arb-raydium/src/{cpmm,clmm,clmm_math/*}.rs` | Separate CPMM and CLMM adapters; CLMM tick, liquidity and swap-step modules |
| Kamino kLend | `crates/arb-kamino-klend/src/lib.rs` | Pinned `klend-interface` fee path, reserve validation, borrow/repay construction |
| Route discovery | `crates/arb-strategy/src/graph.rs` | Directed token/pool graph and multi-hop cycles |
| Sizing | `crates/arb-strategy/src/optimizer.rs`, `single_bin.rs` | Bounded candidate evaluation; explicitly avoids assuming DLMM profit is smooth/unimodal |
| Cost model | `crates/arb-strategy/src/costs.rs` | Token-2022 and external costs, freshness-bounded oracle conversion and ledger primitives |
| Risk | `crates/arb-strategy/src/risk.rs` | Risk gates |
| Candidate evaluation | `crates/arb-executor/src/loop_eval.rs` | Quote/sizing/cost/risk stage, separate from signing/submission |
| Transaction construction | `crates/arb-tx/src/lib.rs` | Atomic borrow/swap/repay composition and Transaction V1 limits |
| Runtime / scanning | `apps/bot/src/scanner/scan_multi/*`, `apps/bot/src/*` | Discovery, snapshots, hydration, simulation and runtime orchestration |
| Existing protocol research | `docs/knowledge/protocols/*`, `Solana-DeFi-Knowledge/*` | Local research and integration notes already exist |

This means the work must be an audit-and-parity program, not a greenfield rewrite. In particular:
- DLMM's quote path should remain delegated to its pinned official `commons` implementation unless a measured gap justifies a separately reviewed replacement.
- DAMM v2's local math needs source-version and differential-parity evidence, not another parallel quote implementation.
- Raydium's CPMM and CLMM must retain their different fee denominators, state models and boundary rules.
- Kamino fee and instruction logic must remain tied to the pinned `klend-interface` revision and exact reserve snapshot.

## 3. Required normalized contracts

### 3.1 Quote input

Every adapter quote must be reproducible from an immutable snapshot and an explicit request:

```rust
struct QuoteRequest {
    pool: Pubkey,
    mint_in: Pubkey,
    mint_out: Pubkey,
    amount_mode: ExactInOrExactOut,
    amount_raw: u64,
    max_price_impact_bps: Option<u32>,
}
```

The actual code may use existing types; do not introduce duplicate public types if `arb_protocol_interface` already represents the same contract.

The quote input must resolve:
- pool and config account bytes, owner and discriminator;
- vault balances and mint identities/decimals;
- token program IDs and Token-2022 extensions;
- protocol-specific bin arrays, tick arrays, bitmap extensions, oracle/clock or scheduler state;
- coherent context slot, account write versions/hashes and quote provenance;
- exact SDK/program revision and quote mode.

### 3.2 Quote output

Use the existing `ProtocolQuote` contract where possible. Verify that it can represent all fields below without ambiguity:

- input/output mint and amount mode;
- requested and consumed input raw amounts;
- gross output and user-received net output raw amounts;
- pool fee amount, fee token, fee denominator/precision and fee placement;
- protocol/fund/creator/referral allocations, distinguished from extra trader costs;
- Token-2022 input/output transfer fees and required hook accounts;
- end price, price impact and minimum output/slippage bound;
- required account metas, writable/signer flags and ordered remaining accounts;
- context slot, per-account provenance/digest and source version;
- unsupported/unknown fee or account state as an explicit rejection, never zero.

**Unit rule:** raw token units remain attached to their mint. Lamports remain lamports. Conversion to loan-mint units is explicit, conservative and tied to a fresh quote with slot/time provenance.

## 4. Function and formula mapping into SOLANA-HFT

The names in `solana-info` are a mix of protocol functions, derived operations and engineering algorithms. Before adding any symbol, locate its existing implementation. Do not create a second copy just to match a catalog name.

| Knowledge operation | Target location | Required inputs | Required output / invariant | Work |
|---|---|---|---|---|
| `mul_div_floor`, `mul_div_ceil` | `arb-math` | checked integers, numerator, denominator | exact integer result with explicit rounding and overflow error | audit all adapters use shared primitives where semantics match |
| CPMM exact-in / exact-out | `arb-raydium/src/cpmm.rs`; DAMM v2 only where its own source model matches | decoded reserves, amount, fee config, fee side | gross/net output and exact fee rounding | compare to official SDK/program vectors; do not apply generic CPMM to DLMM |
| CLMM tick conversion | `arb-raydium/src/clmm_math/tick_math.rs` | tick or sqrt price, Q64.64/Q-format | exact bounded conversion | parity tests for min/max ticks and rounding edges |
| CLMM swap step | `arb-raydium/src/clmm_math/{swap,swap_step,liquidity,tick_array,traversal}.rs` | sqrt price, liquidity, tick target, amount, fee config | consumed input, output, fee, next sqrt price and crossed ticks | compare each step and multi-tick route with pinned Raydium source |
| DLMM bin price / bin walk | `arb-meteora-dlmm/src/lib.rs` via pinned `commons` | pair, active bin, bin step, bin arrays, clock/oracle and token mints | exact-in output and required account set | preserve SDK authority; verify quote/build account parity and boundary coverage |
| DLMM variable fee | pinned `commons` path | volatility accumulator/reference, control, bin step, filter/decay periods, timestamp | capped fee with protocol rounding | differential vectors for fee modes and volatility transitions |
| DAMM v2 `get_total_trading_fee_numerator`, fee scheduler and dynamic fee | `arb-damm-v2/src/fees.rs` | base fee mode, cliff, scheduler state, dynamic fee state, time/price | capped numerator, trader fee and fee split | map every field to pinned cp-amm source; test linear/exponential/market-cap modes |
| DAMM v2 state decode | `arb-damm-v2/src/state.rs` | owner, discriminator, account bytes and layout revision | typed pool state with verified offsets | verify offsets against pinned IDL/source and immutable fixtures |
| DAMM v2 swap math | `arb-damm-v2/src/swap_math.rs` | pool state, direction, raw input, range/reserve and fee data | exact raw output, fee and terminal state | parity across compounding and concentrated modes; reject unsupported modes |
| Kamino reserve/fee | `arb-kamino-klend/src/lib.rs` | reserve snapshot, status, available liquidity, fee SF, referrer path | principal, exact fee and repay terms | compare U68F60 rounding to pinned `klend-interface` and source |
| Kamino borrow/repay instructions | `arb-kamino-klend` + `arb-tx` | reserve, principal, user accounts, final instruction ordering | valid borrow/repay pair and exact borrow index | test account order, matching principal/reserve, one pair, top-level only |
| `compose_quotes` / route evaluation | `arb-strategy/src/graph.rs` and existing evaluation modules | exact quote for each hop, same snapshot | chained raw output and full route provenance | ensure every hop consumes prior hop's actual net output |
| `marginal_rate` / cycle discovery | `arb-strategy/src/graph.rs` | pool edges and directional rates | candidate cycle only | treat as discovery hint, never proof of profitability |
| `optimize_amount`, `optimize_loan_amount` | `arb-strategy/src/optimizer.rs` | bounds, budget, exact evaluator, depth and costs | best feasible integer candidate and diagnostics | test bin/tick/scheduler boundaries; preserve bounded evaluation budget |
| `optimal_single_bin_borrow` | `arb-strategy/src/single_bin.rs` | one-bin + supported second-leg model | analytic warm start only | never use as universal multi-bin/multi-hop result |
| `net_profit`, `expected_value`, `decision_score` | `arb-strategy/src/costs.rs`, `evaluation.rs`, `arb-executor` | all fee components, oracle provenance, landing inputs | conservative net and optional landing-adjusted score | prove no double subtraction and reject unknown cost inputs |
| `priority_fee_lamports` | `arb-executor/src/priority_fee.rs` and transaction config | requested CU limit and CU price or total fee per transaction version | exact lamports | keep legacy compute-budget semantics separate from Transaction V1 total-fee semantics |
| Jito tip | `arb-executor/src/tip_floor.rs`, `arb-tx` | tip policy, floor, destination and route economics | separate tip transfer and ledger entry | never merge tip with priority fee |
| realized P&L / double-entry ledger | `apps/bot/src/realized_pnl_ledger.rs`, transaction reconciliation | pre/post token balances, signature, fees and valuation provenance | realized per-mint delta and quote-currency P&L | reconcile actual settlement, not predicted quote |

## 5. Protocol-by-protocol implementation plan

### Phase A — Shared math and quote contract

1. Inventory all shared arithmetic in `arb-math`; identify duplicate helpers and document their rounding behavior.
2. Add or complete a typed fee breakdown so pool fee, protocol allocation, transfer fee, lender fee, priority fee and tip cannot be confused.
3. Confirm the normalized quote contract preserves gross and net outputs and fee placement.
4. Add provenance fields needed to reproduce the quote: snapshot slot, account digests, SDK/program pin and timestamp.
5. Add unit tests for zero denominator, overflow, underflow, maximum values and floor/ceiling edge cases.

**Exit gate:** no adapter can return an apparently executable quote with an unknown fee, missing required account or ambiguous unit.

### Phase B — Meteora DLMM

1. Audit the current pinned `commons` dependency and record exact revision and package/source path.
2. Trace the HFT adapter from pair/bin-array decode to `quote_exact_in`, transfer fee handling, account selection and swap instruction build.
3. Verify classic DLMM bin-price Q64.64 semantics, active-bin direction, bin exhaustion and traversal across multiple arrays.
4. Verify dynamic-fee pre-swap reference, accumulator decay, post-swap update and fee-on-input / fee-included modes against the exact pinned implementation.
5. Verify Token-2022 transfer-fee and transfer-hook acceptance/rejection behavior. Do not claim arbitrary active hooks are supported if the instruction builder cannot supply their remaining accounts.
6. Differential-test exact-in and exact-out where supported, single-bin and multi-bin cases, exact boundary exhaustion, missing BinArray, stale slot and token extension cases.
7. Ensure the instruction builder uses precisely the accounts and state digest that produced the quote.

**Exit gate:** quote parity with pinned official SDK for canonical vectors and no quote/build state drift.

### Phase C — Meteora DAMM v2

1. Pin the exact cp-amm source revision corresponding to the local fee and state implementation.
2. Verify all account offsets/discriminator and pool layout against IDL/source fixtures.
3. Trace base fee modes: time-linear, time-exponential, rate limiter, market-cap linear and market-cap exponential.
4. Trace dynamic fee accumulator, Q64.64 price references, period transitions and max fee versions.
5. Verify fee rounding: trader fee ceiling, protocol split rounding and any compounding fee path.
6. Verify concentrated-range versus compounding reserve/price math independently.
7. Apply Token-2022 transfer-fee and transfer-hook rules to the actual transfer path, not as a generic pool fee.
8. Differential-test local Rust quote against pinned official SDK/program vectors for each mode and boundary.

**Exit gate:** every supported mode has source provenance and differential tests; unsupported modes reject explicitly.

### Phase D — Raydium CPMM and CLMM

1. CPMM: verify effective reserves, vault amount excluding accrued fees, AmmConfig, trade fee denominator, fee-side flags, creator/fund split and Token-2022 transfer effects.
2. CLMM: verify sqrt-price/tick conversion, liquidity math, swap-step input/output, fee rounding, tick crossing and bitmap/tick-array traversal.
3. Preserve protocol-specific fee denominators; never share a generic fee formula where deployed semantics differ.
4. Add exact-in/exact-out parity vectors at small amounts, fee-rounding edges, tick boundaries and multi-tick traversal.
5. Confirm account metas and remaining tick arrays generated by the builder correspond to the quote's actual traversal.

**Exit gate:** CPMM and CLMM pass separate parity suites and no generic reserve approximation reaches executable quote output.

### Phase E — Kamino flash loan and atomic transaction

1. Verify the pinned `klend-interface` revision and program source commit match the documented instruction contract.
2. Decode reserve state and reject disabled sentinel, inactive/emergency reserve, stale snapshot and insufficient liquidity.
3. Verify U68F60 fee calculation, rounding-away behavior and minimum raw-unit treatment against source.
4. Build exactly one top-level borrow and one matching repay in the same transaction.
5. Compute `borrowInstructionIndex` only after final instruction ordering; verify same reserve, principal and ordered account arrays.
6. Validate the final closing swap output covers principal plus fee before composition.
7. Keep network fee, priority fee, Jito tip, ATA/rent and Token-2022 costs separate.
8. Test transaction rejection for incorrect index, mismatched principal, reserve, account order, missing repay and repay before borrow.

**Exit gate:** deterministic unit/fixture tests plus full transaction simulation; no live submit required.

### Phase F — Route graph, sizing and risk

1. Ensure every graph edge has protocol identity, direction, mint identity, mechanism and quote provenance.
2. Use marginal rates only to prune/order candidate cycles; exact integer quotes decide feasibility.
3. Compose all hops from the actual prior-hop output. Reject mixed-slot or mismatched mint identity.
4. Generate candidate sizes from depth, bin/tick boundaries, fee scheduler transitions and lender liquidity.
5. Use bounded search and record evaluated, infeasible and budget-skipped candidates.
6. Optimize conservative net profit or landing-adjusted expected value only after every cost is known.
7. Apply independent caps: max loan, pool depth, price impact, max hops, account metas, transaction bytes, CU, freshness, minimum profit and loss limits.
8. Differential-check optimizer results against exhaustive search on small discrete domains.

**Exit gate:** route and optimizer tests cover discontinuities and demonstrate no missed feasible boundary in bounded reference domains.

### Phase G — Execution and realized settlement

1. Recheck transaction version-specific constraints. Transaction V1 uses its own message configuration; do not blindly apply legacy Compute Budget instruction assumptions.
2. Validate packet/serialized size, inline account count, duplicate keys, compute and loaded-account limits.
3. Simulate the exact final transaction and inspect logs and postconditions.
4. Keep simulation, submission, landing and settlement as distinct states.
5. Reconcile actual pre/post token balances and actual network fee/tip with the predicted ledger.
6. Persist rejection reason, source versions, state provenance, quote, size, fee ledger, simulation and signature/landing result.

**Exit gate:** a successful simulation and a landed Devnet transaction are reported as separate evidence. Mainnet canary remains disabled unless separately authorized and reviewed.

## 6. Test and validation matrix

| Layer | Minimum tests | Evidence required |
|---|---|---|
| Integer math | floor/ceil, overflow, zero denominator, boundary values | deterministic unit + property tests |
| Protocol state | owner/discriminator/layout, missing accounts, wrong mint/token program | fixtures tied to source revision |
| Adapter quote | exact-in/out, fee modes, rounding, token extensions | differential parity to pinned official SDK |
| DLMM traversal | one bin, multiple bins, array boundary, missing array | canonical and live-captured snapshot vectors |
| CLMM traversal | one tick, multiple ticks, liquidity changes, bitmap boundary | Raydium parity vectors |
| DAMM v2 scheduler | all supported modes, time/price transition, fee caps | source-derived vectors |
| Kamino | fee rounding, disabled reserve, borrow/repay index and account matching | pinned source and transaction fixtures |
| Route graph | two-hop and multi-hop, duplicate pool, mint mismatch, mixed snapshot | deterministic graph tests |
| Sizing | discontinuities, bounds, budget exhaustion, exhaustive small domain | optimizer-vs-exhaustive comparison |
| Costs | each fee once, unknown cost rejection, conservative conversion | ledger invariants |
| Transaction | size, accounts, CU, repay coverage, simulation errors | composition tests and simulation artifact |
| Settlement | actual balances vs predicted amounts and fees | signed/landed test artifact where authorized |

### Required CI commands

Run these on the final implementation branch, not just on an earlier commit:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --workspace --locked
```

Then run the relevant GitHub Actions workflows and Devnet-only smoke tests. Record commit SHA and artifacts. Do not enable live submission to validate quote math or scanner changes.

## 7. Execution order and deliverables

| Step | Deliverable | Dependency |
|---|---|---|
| 0 | Baseline inventory and source-pin matrix | none |
| 1 | Shared quote/fee/provenance contract audit | step 0 |
| 2 | DLMM parity and boundary report | step 1 |
| 3 | DAMM v2 source-parity report | step 1 |
| 4 | Raydium CPMM/CLMM parity report | step 1 |
| 5 | Kamino fee/instruction parity report | step 1 |
| 6 | Route/sizing/cost integration audit | steps 2–5 |
| 7 | Transaction/simulation/settlement validation | step 6 |
| 8 | Consolidated acceptance report and PR | steps 0–7 |

Each implementation change should be small, scoped to one layer/protocol, have regression tests, and be independently reviewable. Avoid combining broad refactors with math corrections.

## 8. Out of scope until explicitly added

- Meteora DBC and LaunchLab adapters: knowledge exists in the reference corpus, but their presence as supported executable adapters in the reviewed SOLANA-HFT workspace was not established. Treat as future integrations, not current capabilities.
- Meteora DLMM Pro: separate product and quote contract; do not assume classic DLMM adapter support.
- Any new protocol or flash lender without pinned program ID, source/IDL and test vectors.
- Mainnet live-trading enablement, signer changes, secret changes or strategy parameter tuning for profit claims.

## 9. Definition of done

A formula is not “applied” because it appears in a Markdown file. It is applied only when:
- its source and version are pinned;
- the target function and data flow are identified;
- inputs, outputs, units, precision and rounding are documented;
- the implementation matches source semantics;
- differential and regression tests pass;
- downstream sizing and accounting consume it once and correctly;
- the final transaction's account set and repayment invariant are validated;
- CI and the required simulation evidence pass on the final commit.

**Operating principle:** `solana-info` is the knowledge authority; `SOLANA-HFT` is the executable implementation. Any future change to the bot must link its code, tests and evidence back to the corresponding knowledge entry and exact upstream source revision.
