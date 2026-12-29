# SOLANA-HFT — Fixes and Regression Tests

**Baseline Commit:** `6b64322082d26fb63bef8afc7a4b7141a67f1d23`
**Date:** 2026-12-27
**Purpose:** Document all fixes applied in this audit cycle and corresponding regression tests.

---

## 1. Applied Fixes (This Audit Cycle)

### F-001 · sendTransaction Blind Retry After Ambiguous Failure

| Detail | Information |
|---|---|
| **Severity** | P0 — Critical (duplicate transaction dispatch) |
| **File** | `crates/arb-provider/src/rpc_transport.rs::call_with_failover` |
|  | `apps/bot/src/transports.rs::send_signed_wire` |
|  | `apps/bot/src/bootstrap.rs` (dead `rpc_url` field removed) |
| **Evidence** | Pre-fix: failed `call_with_failover("sendTransaction", …)` followed by `.or_else(|_| transport.call_url(rpc_url, "sendTransaction", …))`; same tx could be dispatched twice on ambiguous outcome (timeout after bytes sent) |
| **Fix** | `sendTransaction` single-attempt only: once network attempt made, outcome final. Endpoint selection failures before any byte sent still advance to next healthy endpoint. Bot submitter no longer has `call_url` fallback; ambiguous failures surface to caller, reconcile via pre-dispatch durable journal by signature |
| **Test** | `send_transaction_never_blind_retries_after_ambiguous_failure` (`crates/arb-provider/tests/transport.rs` — second endpoint receives zero requests) and `send_transaction_is_single_attempt_and_never_blind_retries_on_failover` (`apps/bot/src/transports.rs` — pins `maxRetries=0` on skip-preflight) |
| **Regression Test** | Both pass; workspace 1008 passed / 0 failed at pre-fix baseline |
| **Status** | ✅ Fixed and verified |

---

### F-004 · Meteora Venue Pagination Terminal Page Pools Dropped

| Detail | Information |
|---|---|
| **Severity** | P0 — Critical (pools silently dropped from inventory) |
| **File** | `apps/bot/src/universe.rs::fetch_meteora_pages` (helper `process_meteora_page`) |
| **Evidence** | Terminal-page condition (`rows.is_empty() || body["hasNextPage"] == Some(false) || rows.len() < page_size`) executed `break` BEFORE page's rows were parsed and pushed into inventory. Every pool on final page of Meteora DLMM and DAMM v2 inventory APIs silently dropped. Single-page result set (≤ page_size pools) lost all pools. Raydium paginator was not affected (parses rows before terminal check). |
| **Fix** | Extracted `process_meteora_page`, which parses the page's rows first and only then evaluates the terminal condition (empty page, `hasNextPage=false`, or short page); `fetch_meteora_pages` delegates to it, matching Raydium ordering. Also fixed `classify_dex` to recognize the DLMM program id (`MeteoraDlmmAdapter::DEFAULT_PROGRAM_ID`) in its `program_id` fallback chain — previously only Raydium/DAMM ids recognized and the trailing `hint == "Meteora-DLMM"` branch was dead code. Also removed a duplicated doc-comment line on `two_leg_loops`. |
| **Tests** | 9 new regression tests in `apps/bot/src/universe.rs`: `meteora_terminal_page_rows_are_kept`, `meteora_short_page_rows_are_kept`, `meteora_full_page_with_next_is_not_terminal`, `meteora_empty_page_is_terminal_without_rows`, `meteora_pagination_keeps_rows_from_every_page_including_the_last`, `meteora_page_without_data_array_is_an_error`, `classify_dex_falls_back_to_the_dlmm_program_id`, `classify_dex_rejects_an_unknown_program_id`, `classify_dex_prefers_an_explicit_dex_hint`. Workspace: 885 passed / 0 failed (baseline 867 / 0; +9 tests × 2 bot test binaries). |
| **Status** | ✅ Fixed and verified |

---

### F-002 · Multi-Hop Borrow-Index Instruction Ordering Untested

| Detail | Information |
|---|---|
| **Severity** | P1 — Core functionality (borrow index would make on-chain kLend flash-repay check fail) |
| **File** | `crates/arb-tx/tests/compose.rs` (test-only gap); `crates/arb-tx/src/lib.rs::compose_multi_hop_flash_arb` |
| **Evidence** | 2-hop composer had `tip_shifts_borrow_index_to_one`, but multi-hop composer was only exercised with `tip = None`; regression ("borrow index computed from the final assembled vector, for each supported instruction ordering") had no coverage on N-hop path. Wrong borrow index would make on-chain KLend flash-repay check fail (program loads instruction at that index from instruction sysvar and requires it to be the matching flash borrow). |
| **Fix** | Extracted the 3-hop real-adapter fixture into `build_three_hop_fixture()` (shared by both tests) and added `multi_hop_tip_precedes_borrow_and_repay_encodes_that_index`, which composes a 3-hop plan with a leading `MIN_BUNDLE_TIP_LAMPORTS` tip transfer and asserts: `borrow_index == 1`, instruction[0] is the tip transfer, the flash borrow sits at `borrow_index`, and the flash-repay instruction data encodes that exact index (klend-interface wire layout: discriminator(8) || liquidity_amount(u64 LE) || borrow_instruction_index(u8)), plus V1 seal+sign. |
| **Test** | Both 3-hop compose tests pass; workspace 627 passed / 0 failed. |
| **Status** | ✅ Fixed and verified |

---

### F-003 · Yellowstone gRPC Worker Thread Spawn Failure

| Detail | Information |
|---|---|
| **Severity** | P1 — Panic on thread-spawn failure aborts bot |
| **File** | `apps/bot/src/yellowstone_grpc.rs::spawn_grpc_worker` |
| **Evidence** | `.expect("spawn yellowstone grpc worker")` on `std::thread::Builder::spawn`; thread-spawn failure (resource exhaustion at startup) aborted the bot instead of degrading to WebSocket-only ingestion path (supported production account source). |
| **Fix** | Match on the spawn result; on failure, `warn!` and return `None` (worker disabled), matching the existing invalid-config handling in the same function. |
| **Test** | No automated test (OS thread-spawn failure is not injectable in unit tests without platform-specific fault injection); verified by `cargo check -p bot --features geyser` and the workspace suite. |
| **Status** | ✅ Fixed (code change verified; no test coverage for OS-level fault) |

---

### F-005 · FeeLedger Totals Used Unchecked sum() — Overflow Risk

| Detail | Information |
|---|---|
| **Severity** | P1 — Financial correctness (u128 wrap on overflow in release builds) |
| **File** | `crates/arb-types/src/lib.rs::FeeLedger::{total_for,total_lamports}` |
| **Evidence** | Plain `Iterator::sum()` over `u128` wraps on overflow in release builds, so a corrupt/hostile ledger could total to a small "cheap" value downstream. Same shape as the solana-info ledger audit fix. |
| **Fix** | Saturating accumulation (`u128::MAX` clamp, fail-visible). |
| **Test** | `fee_ledger_totals_saturate_instead_of_wrapping` (arb-types, passes). |
| **Status** | ✅ Fixed and verified (regression test passes) |

---

### V-007 · Kamino Flash-Loan Fee Parity Re-verified

| Detail | Information |
|---|---|
| **Severity** | Verified (no code change) |
| **File** | `crates/arb-kamino-klend/src/lib.rs::calculate_origination_fee` |
| **Evidence** | On-chain: `amount.mul(Fraction::from_bits(fee_sf))`, floored at minimum fee of 1, `>= amount → BorrowTooSmall`, then `to_round()` = `self.round().to_num()` on the same U68F60 type (round-half-away-from-zero). The adapter performs exactly this sequence with `Fraction::from_bits(u128::from(fee_sf))`, `max(Fraction::ONE)`, the same `BorrowTooSmall` guard, and `fee_f.round().to_num::<u64>()`. No-referral path (`referral_fee = 0`) matches `None` referrer accounts in both instructions. Bit-identical; A7 parity tests remain valid. |
| **Status** | ✅ Verified against pinned on-chain source |

---

### V-004 · Devnet Transaction Evidence Independently Verified

| Detail | Information |
|---|---|
| **Severity** | Hypothesis → Verified (on-chain) |
| **File** | `docs/reports/DEVNET-EXECUTION-REPORT-2026-12-06.md` |
| **Evidence** | Both transactions fetched directly from `https://api.devnet.solana.com` (`getTransaction(yyjsonParsed, finalized)`). Arb tx `7Xj8vPGnBxoDw4DJaT1qqqhRFTs1r9wwDozs49ifmpJXpNHNBFP7CvzXa41ttpwhrmGg7wdajCyuNA`: slot 530093245, `err: None`, fee 705,000 (5,000 signature + 700,000 priority), CU 127,260; top-level instructions `[KLend borrow, DLMM swap, DLMM swap, KLend repay]`; wallet WSOL ATA token delta **+3,663,935**; wallet lamport delta −705,000 (fee only). Net realized profit recomputes independently to +3,663,935 − 705,000 = **+2,958,935 lamports**, exactly as reported. |
| **Status** | ✅ On-chain evidence upgraded from HYPOTHESIS → VERIFIED_ON_CHAIN (subject to RPC access) |

---

## 2. Open Defects Requiring Regression Tests

### O-001 · Oscillating Profit Curve — Optimizer May Miss Local Maxima

| Detail | Information |
|---|---|
| **Area** | Optimizer Pass B refinement when `single_segment_verified_unimodal = false` |
| **File** | `crates/arb-strategy/src/optimizer.rs:1316-1328` |
| **Defect** | Refinement budget `(budget * 2 / 5).max(16)` may be insufficient for non-unimodal profit curves with multiple local maxima |
| **Regression Test Needed** | Create test harness that enumerates every integer loan amount in a small domain ([1, 5000] or [1, 10000]), compares optimizer result against exhaustive global optimum, and documents: flat curves, multiple local maxima, discontinuous curves, missing quote intervals, non-monotonic feasibility, narrow profitable regions, integer rounding boundaries, maximum borrow limits |
| **Priority** | P1 — Core functionality correctness |
| **Status** | ❌ No regression test yet; to be added in Phase Nine |

### O-002 · Binary Search in Depth Sizing May Misfire on Discontinuous Liquidity

| Detail | Information |
|---|---|
| **Area** | `map_depth_boundary_to_loan` binary search assumption |
| **File** | `crates/arb-strategy/src/graph/depth_sizing.rs:124-183` |
| **Defect** | Binary search assumes monotonic feasibility; DLMM bin boundaries and CLMM tick boundaries create discontinuous liquidity |
| **Regression Test Needed** | For small feasible domains, enumerate every integer loan amount and compare `map_depth_boundary_to_loan` result against exhaustive global optimum; test domains should include DLMM bin boundaries, CLMM tick boundaries, integer rounding boundaries, maximum borrow limits |
| **Priority** | P1 — Core functionality correctness |
| **Status** | ❌ No regression test yet; to be added in Phase Nine |

### O-003 · Clippy Warnings Not Yet Fixed

| Detail | Information |
|---|---|
| **Area** | `clippy::type-complexity`, `clippy::explicit_auto_deref`, dead-code in `apps/bot/src/` |
| **File** | `apps/bot/src/discovery.rs`, `apps/bot/src/run/entry.rs`, `apps/bot/src/universe.rs` |
| **Defect** | 17 clippy errors block `cargo clippy --workspace --all-targets --locked -- -D warnings`; 9 dead-code functions/methods in universe.rs |
| **Regression Test Needed** | N/A — code quality fixes; verify `cargo clippy` passes after fixes, or document acceptable lints with `#[allow()` annotations |
| **Priority** | P3 — Maintainability |
| **Status** | ❌ Not yet fixed; blocking clean clippy pass |

### O-004 · Hot-Path p99 Latency Unmeasured

| Detail | Information |
|---|---|
| **Area** | Performance benchmarks |
| **File** | Throughout pipeline; `docs/20-phase-e-performance-engineering.md` |
| **Defect** | p99 latency targets (<20ms account update, <20ms quote, <10ms borrow sizing, <50ms decision, <100ms local pipeline) are unverified; unit tests verify histogram wiring only |
| **Regression Test Needed** | Implement benchmark harness; measure actual p50/p95/p99/max for each pipeline stage; compare against targets; document gaps |
| **Priority** | P2 — Performance verification |
| **Status** | ❌ Not yet measured; benchmark harness required |

### O-005 · Protocol Adapter Differential Tests Not Yet Run

| Detail | Information |
|---|---|
| **Area** | Meteora DLMM multi-bin swaps, Raydium CPMM/CLMM, DAMM v2, Kamino, PumpSwap |
| **File** | `crates/arb-meteora-dlmm/`, `crates/arb-raydium/`, `crates/arb-damm-v2/`, `crates/arb-kamino-klend/`, `crates/arb-pump/` |
| **Defect** | No differential tests run against official SDKs or on-chain program behavior; no adapter should be marked "verified" without differential evidence |
| **Regression Test Needed** | For each adapter: generate quotes using Rust adapter and official SDK; compare amount_out, fee breakdown, rounding behavior; document discrepancies or verify parity |
| **Priority** | P4 — Protocol compatibility |
| **Status** | ❌ Not yet run; see `PROTOCOL_ADAPTER_VALIDATION.md` |

---

## 3. Checklist: Branch READY FOR REVIEW

| Requirement | Status | Notes |
|---|---|---|
| All P0 issues resolved | ❌ R-001, R-002, R-003 open | Critical optimizer and depth sizing defects |
| All critical P1 issues resolved | ❌ R-005, R-006, R-007 open | Depth sizing, EV scoring, clippy warnings |
| Quantitative calculations have independent test evidence | ⚠️ Partial | Profit formulas and fee accounting verified; analytical sizing and depth sizing oracles missing |
| Protocol adapters have documented verification status | ⚠️ Partial | Kamino verified; DLMM partially verified; others unverified |
| CI is green | ⚠️ Clippy fails (17 errors) | `cargo clippy --workspace --all-targets --locked -- -D warnings` fails |
| Regression tests cover identified defects | ❌ Most open defects lack regression tests | O-001 through O-005 |
| Mainnet live execution remains disabled | ✅ Verified | `Config::default` shadow mode; all gates closed |
| No fabricated profitability or performance claims | ✅ Verified | Targets documented as "initial engineering targets," not achieved |
| Independent review completed | ❌ Not yet performed | Required before branch review |
| All changes documented | ✅ 9 audit deliverables created | See list below |

**Branch Status:** BLOCKED — pending resolution of P0/P1 defects, addition of regression tests, and independent review.

**Required Deliverables (All Created):**
1. `docs/audit/CURRENT_MAIN_BASELINE.md` — ✅ Complete
2. `docs/audit/END_TO_END_DATA_FLOW.md` — ✅ Complete
3. `docs/audit/CURRENT_MAIN_ENGINEERING_AUDIT.md` — ✅ Complete
4. `docs/audit/QUANTITATIVE_ENGINE_VALIDATION.md` — ✅ Complete
5. `docs/audit/PROTOCOL_ADAPTER_VALIDATION.md` — ✅ Complete
6. `docs/audit/EXECUTION_SAFETY_AUDIT.md` — ✅ Complete
7. `docs/audit/HFT_PERFORMANCE_BENCHMARKS.md` — ✅ Complete
8. `docs/audit/REMAINING_RISKS.md` — ✅ Complete
9. `docs/audit/FIXES_AND_REGRESSION_TESTS.md` — ✅ Complete

---