# SOLANA-HFT — Phase 20: Deep Function-Level Reverse Engineering, Execution Trace & Root-Cause Investigation

**Date:** 2026-12-31
**Branch / HEAD:** `feat/phase4-phase5-20261230` @ `a23ecd78503c9881d85b6804f0169dd82d8af523`
**Investigation Posture:** Read-only reverse engineering (Phases 0–9). **Zero production code, `.env`, secrets, signer configs, or git history modified.** Phase 10 implementation held pending explicit approval of the remediation plan.
**Validation Safety Posture (as exercised by Phase 18–19 runs):** `APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `SCAN_SIMULATE=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `MAX_SLOT_SKEW=0`, `SOLANA_CLUSTER=mainnet-beta`.
*(Note: `.env` on disk currently carries `SCAN_SIMULATE=1` and `MAX_SLOT_SKEW=4`; Phase 18–19 `run_shadow.py` overrode both via process env to `0`. `.env` was NOT modified.)*

---

## 0. Repository State & Evidence Preservation (Phase 0)

- **Working tree state:** 17 tracked modified files (`+3,898 / -206` lines) + 5 untracked source files (`account_integrity_audit.rs`, `immutable_snapshot.rs`, `integrity.rs`, `opportunity_recorder.rs`, `recovery.rs`) + Phase 6–19 report/artifact directories.
- **Staged changes:** None (`git diff --cached --stat` empty).
- **Destructive commands:** Zero run (`git reset`, `git clean`, `git checkout`, `git restore`, `git commit`, `git push` never executed).
- **Modified existing files during Phase 20:** **None.** Only the 6 reports in `docs/reports/PHASE-20-*.md` and 10 artifacts in `artifacts/phase20-reverse-engineering-20261231/` were created.

---

## 1. Executive Summary — Direct Answers to All 10 Questions

1. **What is the actual primary reason no profitable opportunity has been proven?**
   **No single quote-math bug explains it.** A **compounding funnel & sizing choke** combines with competitive spreads on the narrow set of routes evaluated:
   - **97.1% of monitored pools never enter route screening:** `9,258` monitored pools (`680` multi-pool pairs) yield only **`265`** raw DFS routes (`270` unique pools considered, `limit_reached=true`) and **`134–143`** post-spot-screen candidates (`0–1` Raydium-CPMM out of `594`, `2` AMMv4, `0` Pump, `0` Orca, `1` Pareto-collapsed Kamino WSOL reserve).
   - **Loan sizing is silently clamped & constrained:** `SCAN_MAX_LOAN_SIZE_EVALUATIONS=2048` is ignored by `tip_convergence.rs:220-227` (clamped to **`9` fast-path** or **`48` fallback** evals = `36` coarse grid points across `[1_000_000, 3_000_000_000]`); `.env` sets `MIN_LOAN_AMOUNT=1_000_000` (0.001 SOL) and `MAX_PRICE_IMPACT_BPS=50` (0.50%). **`40 / 44` (90.9%)** of Phase 19 exact quotes evaluated at exactly `1_000_000` lamports (`0.001 SOL`).
   - **Fixed-fee floor vs tiny loans:** `convert_cu_price_micro_lamports_with_cap` (`pricing.rs:1125-1129`) floors live samples ≤ `25,000` up to **`25,000` lamports** (+ `5,000` base fee = **`30,000` lamports**, up to **`105,000` lamports** on `veryHigh` spikes) — a **3.0%–10.5% round-trip cost hurdle** on a `0.001 SOL` loan.
   - **56.8% cold Fee Oracle misses (`25 / 44`)** because `register_active_route_fee_keys()` is called lazily inside `evaluation.rs:1201-1206` only *after* a route already enters exact quoting.
   - **61–67% of unique enqueued routes were never dispatched** (`runA: 22/43`, `runB: 75/122`, `runC: 82/123`), and **`71 / 88` (80.7%)** of stale discards + **`26 / 103`** exact-quote rejections are `snapshot_missing_account` (uninitialized tick/bin array PDAs).
   - Across the **44 completed exact quotes** in Phase 19 (`15` fee-complete), all 44 were genuinely gross-negative (`-164` to `-685,139` lamports). Three 120s windows over 2.9% of monitored pools cannot prove that mainnet lacks profitable arbitrage.

2. **Which exact functions are responsible?**
   - Discovery choke: `candidates::build_global_candidates` ([candidates.rs](file:///c:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/candidates.rs#L166-L539)), `RouteGraph::discover_cycles` ([topology.rs](file:///c:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-strategy/src/graph/topology.rs#L130-L215)).
   - Sizing clamp & unproven early return: `optimize_multi_hop_loan_amount_fast_scored_with_impact_limit` & `converge_multi_hop_tip_with_sizing_scored_and_impact_limit` ([tip_convergence.rs](file:///c:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-strategy/src/graph/tip_convergence.rs#L95-L238)).
   - Fee-oracle cold misses & 25k floor: `evaluate_candidate_inner` ([evaluation.rs](file:///c:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/evaluation.rs#L1195-L1215)), `convert_cu_price_micro_lamports_with_cap` ([pricing.rs](file:///c:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/pricing.rs#L1106-L1131)).
   - Snapshot freshness & optional certification gaps: `quote_result_freshness_with_certification` ([quote_workers.rs](file:///c:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/run/quote_workers.rs#L465-L490)), `CaptureContext::from_live` ([immutable_snapshot.rs](file:///c:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/immutable_snapshot.rs#L149-L162)), `evaluate_candidate_inner` ([evaluation.rs](file:///c:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/evaluation.rs#L932-L943)).
   - Scheduler starvation/drift: `QuoteScheduler` ([scheduler.rs](file:///c:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/run/scheduler.rs#L140-L760)).
   - Recovery & negative cache: `try_acquire_recovery_permit` & `record_absence` ([recovery.rs](file:///c:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/recovery.rs#L275-L327)).
   - Recorder key/join bugs: `run` harvest/dispatch ([entry.rs](file:///c:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/run/entry.rs#L2832-L2955)).
   - DEX edge/validation bugs: `clmm.rs:1199`, `swap.rs:340`, `pool_state.rs:326-352`, `cpmm.rs:229-236`, `arb-raydium-amm-v4/src/lib.rs:202-227`, `arb-pump/src/lib.rs:514-565, 956-976`.

3. **Which functions are correct and should NOT be changed?**
   - **Meteora DLMM core quote math** (`commons::quote_exact_in` @ `1532e54`, PDA/reserve/oracle/hook validation, `non_protocol_fee = fee - protocol_fee`, `unique_gross_output`).
   - **DAMM v2 core curve & fee math** (`swap_math.rs:44-155`, `fees.rs:246-497`).
   - **Raydium CLMM core tick/step/dynamic-fee math** (`tick_math.rs`, `liquidity.rs`, `sqrt_price.rs`, `swap_step.rs:23-136`, strict `<` dynamic-fee windows, limit-order tick rejection).
   - **Raydium CPMM core swap math** (`cpmm_swap_base_input`, `cpmm.rs:252-309`, except the 0-fee creator split guard).
   - **Kamino flash-loan exact fee & freshness math** (`arb-kamino-klend/src/lib.rs:176-219`, `808-850`).
   - **Core profit waterfall & integer unit conversions** (`net_profit_waterfall`, `convert_costs_conservative`, `convert_loan_raw_to_lamports`, `MAX_SLOT_SKEW=0` enforcement in `integrity.rs:745` and `immutable_snapshot.rs:154,180,601`).
   - **`spot_filter.rs` fee application** — confirmed `depth_profile` returns fee-excluded rates for `DAMM-V2`, `CPMM`, and `AMMv4`, so no fee double-counting occurs there.
   - **Zero profit-formula mismatches:** Across all `15` fee-complete Phase 19 exact quotes, `net_profit_raw == gross_profit_raw - base_fee - priority_fee - jito_tip` (`kamino_fee_raw` is already inside `gross_profit_raw`) with **`0` mismatches**.

4. **Is the quote math correct for every supported DEX?**
   Core curve math is sound across the 5 active DEXs (`Meteora-DLMM`, `DAMM-V2`, `Raydium-CLMM`, `Raydium-CPMM`, `Raydium-AMMv4`), with specific edge/hygiene bugs detailed in [`PHASE-20-QUOTE-MATH-VALIDATION-2026-12-31.md`](PHASE-20-QUOTE-MATH-VALIDATION-2026-12-31.md). **`Pump.fun` (`arb-pump`) has 3 proven bugs** (inactive in P18/P19 runs — 0 pools). **`Orca CLMM (Whirlpool)` and `PumpSwap AMM` are NOT implemented.**

5. **Is loan sizing optimizing the correct objective?**
   Yes on the exact-quote objective (`out(t) - t - kamino_fee(t) - ceil(external_costs)`), **NO on search coverage**: `tip_convergence.rs` clamps `2048` → `9`/`48`, returns early on unproven `continuous_model_maximum_proven == false`, and omits `price_impact_limit_bps` and dynamic `tip_policy` from the analytical seed.

6. **Is fee calculation complete and consistent?**
   Formulaic consistency is exact (0 mismatches in 15/15 fee-complete quotes; no double-counting; ATA rent excluded). Operational completeness is only **`15 / 44` (34.1%)** in Phase 19 (`25` cold misses, `4` expired) due to lazy key registration and provider cooldowns.

7. **Are opportunities being missed before exact quote?**
   **YES — massively:** `8,988 / 9,258` pools never reach `spot_screen` (`limit_reached=true` at 265 routes); `179 / 288` unique route appearances in Phase 19 events were never dispatched; `71` stale discards and `26` rejections hit missing/uninitialized PDAs; `Orca` and `PumpSwap` are absent.

8. **Are valid opportunities being incorrectly rejected?**
   No proven *profitable* opportunity was observed to be wrongly rejected in P18/P19, **but** (a) `.env` `MAX_PRICE_IMPACT_BPS=50` rejects routes at even `0.001 SOL` (e.g., `runA` SOL/USDC `36/36` evals rejected with `[243, 79] bps`), (b) `V1_PRIORITY_FALLBACK_LAMPORTS=25_000` acts as a hard floor over lower live samples, (c) `scheduler.rs` leaves penalized routes stuck after recovery, and (d) `cpmm.rs:229-236` wrongly rejects 0-fee creator-enabled pools.

9. **What is the largest measurable source of lost opportunity?**
   **Discovery/enumeration starvation (`9,258 → 265` raw routes, only `2.9%` of monitored pools screened)**, followed by **uninitialized-PDA churn (`71` expired + `26` rejected)** and **never-dispatched queued routes (`61–67%`)**.

10. **What are the next three highest-impact fixes?**
    1. **Fix `build_global_candidates` + `RouteGraph::discover_cycles`** (round-robin/diversity-aware pair & DEX enumeration instead of depth-first starvation on the first few WSOL pools) + pre-screen pool tick/bin array initialization during discovery.
    2. **Fix `tip_convergence.rs` sizing clamp & unproven early exit** (honor `SCAN_MAX_LOAN_SIZE_EVALUATIONS`, fall back when `continuous_model_maximum_proven == false`, pass `price_impact_limit_bps` awareness) + review `.env` `MAX_PRICE_IMPACT_BPS` / `V1_PRIORITY_FALLBACK_LAMPORTS` floor policy (keeping safety gates intact).
    3. **Pre-register canonical Fee Oracle keys at route discovery** (closing the `25/44` cold miss gap) **+ fix `quote_result_freshness_with_certification` staleness gate & optional-account certification** (`quote_workers.rs:465-486`, `evaluation.rs:932-943`) **+ fix `OpportunityRecorder` JSON keys and `opportunity_id` join**.

---

## 2. Deliverable Index

| Report | Path |
|---|---|
| Master Report (this file) | [`docs/reports/PHASE-20-FUNCTION-LEVEL-REVERSE-ENGINEERING-2026-12-31.md`](PHASE-20-FUNCTION-LEVEL-REVERSE-ENGINEERING-2026-12-31.md) |
| Root-Cause Matrix | [`docs/reports/PHASE-20-ROOT-CAUSE-MATRIX-2026-12-31.md`](PHASE-20-ROOT-CAUSE-MATRIX-2026-12-31.md) |
| Execution Call Graph | [`docs/reports/PHASE-20-EXECUTION-CALL-GRAPH-2026-12-31.md`](PHASE-20-EXECUTION-CALL-GRAPH-2026-12-31.md) |
| Quote Math Validation | [`docs/reports/PHASE-20-QUOTE-MATH-VALIDATION-2026-12-31.md`](PHASE-20-QUOTE-MATH-VALIDATION-2026-12-31.md) |
| Profit & Fee Forensics | [`docs/reports/PHASE-20-PROFIT-AND-FEE-FORENSICS-2026-12-31.md`](PHASE-20-PROFIT-AND-FEE-FORENSICS-2026-12-31.md) |
| Remediation Plan | [`docs/reports/PHASE-20-REMEDIATION-PLAN-2026-12-31.md`](PHASE-20-REMEDIATION-PLAN-2026-12-31.md) |

Machine-readable artifacts (`artifacts/phase20-reverse-engineering-20261231/`):
`execution_call_graph.json`, `function_inventory.json` (`1,699` functions across 39 core files), `function_dependency_graph.json` (`2,705` call edges), `candidate_lifecycle_replay.jsonl`, `candidate_rejection_funnel.json`, `quote_math_validation.json`, `fee_oracle_trace.json`, `profit_reconstruction.json`, `root_cause_matrix.json`, `missing_evidence.json`.
