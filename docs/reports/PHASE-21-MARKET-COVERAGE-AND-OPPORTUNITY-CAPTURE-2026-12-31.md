# SOLANA-HFT — Phase 21: Market Coverage & Opportunity Capture

**Date:** 2026-12-31
**Branch / HEAD at start:** `feat/phase4-phase5-20261230` @ `a23ecd78` (large pre-existing dirty tree preserved; nothing committed or pushed)
**Safety posture (all shadow runs):** `APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `SCAN_SIMULATE=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `MAX_SLOT_SKEW=0`, `SOLANA_CLUSTER=mainnet-beta` (forced via process env; `.env` never edited)

## Executive verdict

**NO PROFITABLE OPPORTUNITY PROVEN**

Phase 21 removed the measured discovery starvation mechanism, made loan sizing honor its configured budget, separated the priority-fee floor label from the missing-sample fallback, fixed scheduler counter leaks and stale-penalty heap entries, restored recorder joinability, and repaired five source-confirmed DEX adapter defects. Live shadow capture widened materially (spot-screened pools 270 → 783 in targeted runs; post-screen candidates 143/134 → 235), recorder events now join 48/48, and fee completeness rose to 21/48 completed quotes (43.8%, was 34.1%). No completed quote was gross-positive in any window, so no fee-complete net-positive or transaction-feasible candidate exists to simulate. That is a statement about the sampled routes in these windows only — it never proves mainnet lacks arbitrage.

## Answers to the 15 executive verdict questions

1. **Is pair starvation eliminated?** The starvation *mechanism* is eliminated: fair round-robin enumeration produces routes across **353 distinct first-hops pairs** in targeted runs (per-pair counts 1–2) instead of exhausting the budget on the first ~8 pairs. Coverage is still budget-bound (`limit_reached=true`, 427 pre-screen routes from 9,121 graph pools), so truncation remains by design and is now accounted (`route_discovery_accounting` in every run report).
2. **What % of pools were screened?** Targeted runs: **783 / 9,258 = 8.5%** unique pools considered by the spot screener (Phase 19: 270 = 2.9%). 98.5% of monitored pools (9,121) enter the route graph after the per-pair cap of 8.
3. **Quote-ready count?** 776 pools hydrated by the spot screener; 235 post-screen candidates per targeted run; latest-per-route completed exact quotes 11 (runB) / 8 (runC); completed quote *events* (incl. re-quotes) 23 / 24.
4. **Routes per pair / per DEX?** 353 first pairs represented. Hop DEX appearances (targeted): Meteora-DLMM 601, DAMM-V2 202, Raydium-CLMM 106, **Raydium-CPMM 64** (Phase 19: 0–1 CPMM routes). Curated runA: DLMM 180, CLMM 65, DAMM-V2 11.
5. **Is sizing appropriate now?** Search coverage is fixed (caller budget honored to 2,048; unproven analytical roots no longer terminate search; domain boundaries always probed; `selection_reason` + real segments reported). Live outcomes still concentrate at the 1,000,000-lamport minimum (9/11 runB latest, 7/8 runC latest) because the sampled routes are unprofitable at every size — marginal return never exceeds repayment slope — not because search stops early.
6. **Same objective / fee snapshot for sizing and validation?** Yes. The exact-quote objective (`out(t) − t − Kamino(t) − external(t)`, DEX/token fees inside hop outputs) is unchanged; Phase 21 changes only budget honoring, the proven-maximum gate, boundary probes, and honesty of reported fields. No gross-then-different-net path was introduced.
7. **Lost-before-dispatch count?** Scheduler dispatched totals: runA 31, runB 219, runC 281 (event-log dispatched). Pending at shutdown: 14 / 125 / 64. Expired events: 20 / 86 / 127. Losses remain, dominated by queueing against a larger (235) candidate universe — see latency regression in Q10.
8. **PDA pre-screening effect on stale discards?** **Unverified.** Quote-time missing-account classification shipped (pool/tick-array/bin-array labels from pool-state-derived PDAs), but the three windows recorded all 161 negative-cache entries as `missing_unknown_account` (0 tick/bin labels). Either these windows' misses were non-array accounts, or the ±8-array/±16-array derivation ranges did not cover the missing arrays. No stale-discard reduction is claimed; a fixture-level PDA test is the next step.
9. **Fee completeness?** 21/48 completed quote events fee-complete (**43.8%**, Phase 19: 15/44 = 34.1%). Cache hits rose (runB 34 vs 18, runC 52 vs 14 in Phase 19) but misses stayed 47/run: the active-set registry is capped at 64 sets while 235 candidates are registered, and prewarm concurrency is 2. Preregistration alone did not close the gap.
10. **p95 latency?** **Regressed vs Phase 19** because the candidate universe grew: queue-wait p95 runA 4.5s / runB 4.8s / runC 7.8s; scheduler-wait p95 runA 0.5s / runB 25.2s / runC 62.3s (Phase 19 scheduler p95 B 17.8s / C 3.0s). More coverage was bought with queue delay at fixed worker count — an honest trade-off to tune next (worker count / screener throughput), not hidden.
11. **Gross-positive?** **0 / 48** completed quote events (0 latest-per-route). Best gross: runA −429 (span funnel), runB −238, runC −224 lamports.
12. **Fee-complete net-positive?** **0.** Best fee-complete net: runB −105,238, runC −40,331 lamports.
13. **Transaction-feasible?** None qualified; simulation was not run (`SCAN_SIMULATE=0`, zero candidates reached qualification). Not exercised, not claimed.
14. **Proven bugs vs market conditions?** Proven code defects fixed in Phase 21 are listed in `PHASE-21-ROOT-CAUSE-RESOLUTION-2026-12-31.md`. The remaining zero gross-positive result on sampled routes is a market observation on a narrow sample (8.5% of pools screened).
15. **Next highest-impact task?** Raise the Fee Oracle active-set registry cap (64 → ≥256 sets) and prewarm concurrency so preregistered canonical sets actually stay warm for the 235-candidate universe; fee completeness gates every net-profit verdict. Close second: raise the spot-screener pool budget (still 91.5% of pools unscreened).

## Phase 20 → Phase 21 quantitative comparison

| Metric | Phase 19/20 baseline | Phase 21 (runB/runC targeted) |
|---|---|---|
| Monitored pools | 9,258 | 9,258 |
| Unique pools spot-screened | 270 (2.9%) | **783 (8.5%)** |
| Raw routes discovered | 265 (limit_reached) | **427** (limit_reached, accounted) |
| Post-screen candidates | 143 / 134 | **235 / 235** |
| CPMM routes | 0–1 | CPMM hop appearances **64** |
| Completed quote events | 44 | 48 (1 / 23 / 24) |
| Fee-complete quotes | 15/44 (34.1%) | **21/48 (43.8%)** |
| Cold fee misses at quote | 25/44 (56.8%) | hits 34/52/run; misses still 47/run (registry cap) |
| Quotes at exact min loan | 40/44 | 16/19 latest-per-route (still min-bound, routes unprofitable at all sizes) |
| `opportunity_id` join | 0/44 | **48/48 completed events join enqueued+dispatched** |
| `exact_output_raw` recorded | 0/44 | **48/48** |
| Recorder dropped | 0 (degraded=false) | 0 (degraded=false, 11,143 events) |
| Gross-positive / net-positive | 0 / 0 | 0 / 0 |
| Best gross | −164 | −224 (runC) |
| Snapshot slot skew | 0 | 0 (all runs) |

## Verification (exact commands and results)

```text
cargo fmt --all -- --check                                  exit 0 (PASS)
cargo clippy --workspace --all-targets -- -D warnings       exit 0 (PASS, 0 warnings)
cargo test -p arb-strategy --quiet                          PASS (212 lib + suites)
cargo test -p arb-raydium -p arb-raydium-amm-v4 -p arb-pump PASS (after fixture updates)
cargo test -p bot phase21 --quiet                           PASS (3 tests)
cargo test -p bot scheduler:: --quiet                       PASS (13 tests)
cargo test -p bot pricing:: --quiet                         PASS (37 tests)
cargo test --workspace --quiet                              PASS (1583 passed, 0 failed, 2 ignored)
cargo build --release -p bot --bin scan_multi               PASS (3m34s)
```

Shadow validation: `runA-curated` exit 0 (189s), `runB-targeted` exit 0 (284s), `runC-targeted` exit 0 (276s), each 120s watch + 45s drain, `simulation_enabled=false` verified in every report, no submission path enabled. Logs/reports are scrubbed of RPC URLs/credentials by the runner.

## Hardcoding review

- No secrets, endpoints, or business thresholds added. New constants are protocol-derived and documented at their sites: DLMM 70 bins/array (protocol KB 01), Raydium CLMM tick-array width 60 × spacing (`TICK_ARRAY_SIZE=60` in arb-raydium), Token-2022 extension indices (verified against pinned spl-token-2022 8.0.1), sl
