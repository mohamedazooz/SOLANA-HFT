# SOLANA-HFT — Phase 6 Report: RPC Resilience, Slot-Coherent Snapshots & Live Fee Readiness

**Date:** 2026-12-30
**Branch / HEAD at start:** `feat/phase4-phase5-20261230` @ `a23ecd78503c9881d85b6804f0169dd82d8af523` (clean tree)
**Mode & Cluster:** Shadow-only (`APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta`, `SCAN_SIMULATE=0`, 4 fixed workers, WSOL-only Kamino flash loans). No signing, no simulation, no submission at any point.
**Artifacts:** [`artifacts/phase6-20261230/`](../../artifacts/phase6-20261230) (provider benchmark, 3 comparable shadow runs + 1 labeled diagnostic run, test/clippy/fmt logs; secret scan: 0 hits)
**Skill:** `C:\Users\azoozz\.cursor\skills\phase6-rpc-resilience-fee-readiness\SKILL.md`

---

## 1. Executive Summary

Phase 6 attacked the three bottlenecks proven by Phase 5 — shared-pool priority-fee saturation, single-class provider cooldowns, and unmeasured slot skew — without touching quote math, sizing, fee formulas, Token-2022 gates, or live defaults.

- **Fee pool separation (mechanism `PASS`, live cold latency still `FAIL` at 400ms):** Sync (gross-positive/probe) fee fetches now run in a dedicated in-flight pool (`MAX_CONCURRENT_SYNC_PRIORITY_FEE_FETCHES=2`) separate from background warmers (`2`). Across the 3 comparable runs, `sync_concurrency_saturated=0` in every run (Phase 5 probes failed 3–5 of 5 on saturation). All 15 cold probes still failed at the unchanged 400ms budget because measured fee-endpoint RTT in this window is ~700–1,000ms p50 — a provider/network physics limit, not semaphore starvation. A separately labeled diagnostic run (Run D, `SCAN_PRIORITY_FEE_SYNC_TIMEOUT_MS=1500`, **not** comparable) produced `sync_live_observed=2` and 2/5 probe results with `costs_complete=true`, proving the separated pipeline completes end-to-end when the budget covers real RTT.
- **Provider-aware cooldowns:** Fee failures are now classified (`RateLimited`/`Forbidden`/`Transient`/`InvalidSample`) with bounded, class-differentiated cooldowns (transient: 1s→8s exponential, capped; 429: ≥refresh doubling to 60s; 403: ≥30s to 300s; invalid sample: never). Consecutive-failure streaks reset on success. Helius gets one bounded retry only when >150ms of budget remains. Run telemetry: 23–25 transient failures, 0 rate-limited, 0 forbidden, 34–44 cooldown skips per comparable run.
- **Slot coherence (`PASS` mechanics):** Coalescer now records slot skew (max 29/15/13 slots, avg ≈0.3–0.44) and coherent-refetch counts (15/17/16 refetches covering 278/278/468 keys); coherent refetches now compute revision digests like the primary path (previously `None`). `context_slot_mismatch_count` keys: 155/75/267 — all coerced to same-slot refetches, zero incoherent snapshots consumed, `clock_temporal_cache_enabled=false` in all runs, lifecycle invariants hold in all runs.
- **Provider health observability:** Deterministic `RpcProviderHealth {Healthy, Degraded, Cooldown, Unavailable}` derivation is now reported per provider in `rpc_singleflight_and_concurrency.per_provider` (all three providers ended `degraded` in this degraded window — honest, not healthy-washed). Selection order is unchanged (primary pinned, fallbacks by EWMA), so reporting cannot cause incoherent switching.
- **Lifecycle:** `snapshot_missing_account` terminal reason is live-proven (Run B: 3, Run C: 2; previously `unclassified`). `duplicate_completion_detected=0`, `invalid_transition_detected=0`, `accounting_invariant_holds=true` in Runs A–D.
- **Profitability:** 0 gross-positive, 0 net-positive in all runs. Simulation and mainnet submission remain **not justified / not ready**.

RPC latency did **not** improve against Phase 5 in these windows (batch-fetch p50 923–1,448ms vs 678–1,125ms; see §13 caveat) — the provider/network regime degraded further, which is itself the Phase A attribution result: the scanner is RPC-bound, not CPU-bound (`quote_execution_cpu` p50 29–37ms vs RPC p50 ~1s).

## 2. Initial Git State

- Branch `feat/phase4-phase5-20261230`, HEAD `a23ecd7`, working tree clean (`git status --short` empty, `git diff --stat` empty, `git diff --check` clean).
- No commit, push, reset, clean, or branch change performed during Phase 6.
- `.env` was never edited; shadow safety flags were forced as process-env overrides only (`.env` contains `SCAN_SIMULATE=1`, overridden to `0` for every run).

## 3. Files Changed

| File | Change | Why |
|---|---|---|
| `apps/bot/src/scanner/scan_multi/pricing.rs` | Separate sync fee pool; `FeeProviderFailure` classification (HTTP status + error text); `fee_provider_cooldown_duration` bounded class cooldowns; consecutive-failure streaks; one bounded Helius transient retry gated on remaining budget; fee telemetry counters + `priority_fee_telemetry_summary()`; `SCAN_PRIORITY_FEE_SYNC_TIMEOUT_MS` (default unchanged 400ms, clamp 100–2000); probe JSON gains telemetry; ±tests | Phase C P0: remove shared-semaphore saturation and one-size-fits-all cooldowns; make fee behavior observable |
| `apps/bot/src/scanner/scan_multi/snapshot.rs` | `RpcProviderHealth` pure derivation + per-provider health summary wiring; coalescer slot-skew/coherent-refetch metrics; revision digest on coherent refetch; ±tests | Phase A/B observability and coherence evidence; no selection-semantics change |
| `crates/arb-errors/src/lib.rs` | `missing from coherent snapshot` → `snapshot_missing_account` (SnapshotState) before generic missing-reserve rule; +2 classifier cases | Phase E: kill the Phase-5 `unclassified` terminal reason |
| `apps/bot/src/scanner/scan_multi/run/entry.rs` | Always emit `priority_fee_telemetry` in report JSON | Phase C/E observability even when probe disabled |
| `.env.example`, `crates/arb-config/src/lib.rs` | Register `SCAN_PRIORITY_FEE_SYNC_TIMEOUT_MS=400` | Env guard parity for the new optional knob |
| `artifacts/phase6-20261230/` (new) | Benchmark + runner + scrubber scripts, benchmark JSON, 4 run reports/logs, comparison extracts, fmt/clippy/test/build logs | Evidence bundle |
| `docs/reports/PHASE-6-...md` (new), `.agent/todo.md`, `.agent/STATE.md` | This report; checklist/state sync | Documentation sync |

No changes to: DEX adapters, quote/sizing math, fee formulas, Token-2022 policy, Kamino semantics, transaction construction, worker count (4), provider selection order, Clock handling, or live defaults.

## 4. Root Causes Proven by Evidence

1. **Shared fee semaphore saturation (Phase 5 probe failure, now fixed mechanically).** Background threads (2s budget) and sync leaders (400ms) shared one in-flight pool capped at 2 (`pricing.rs` pre-Phase-6). Phase 5: probes 3–5 returned `configured-cap-rpc-concurrency-saturated`. Phase 6 comparable runs: `sync_concurrency_saturated=0`, `sync_attempts=5/5` per run — every probe issued a real request. Remaining probe failures are `provider_unavailable`/`-cooldown` after actual attempts.
2. **One-size-fits-all fee cooldown.** Any fee-provider error cooled the provider for the full `refresh` window (5s default, 10s in this `.env`) regardless of cause, and Helius errors lost HTTP status entirely (`map_err` to a unit variant). One slow response therefore blocked a provider for 10s. Now class-differentiated (see §9).
3. **Cold sync budget vs real RTT.** Identical-workload benchmark (§6) and background-refresh outcomes (live 3/22, 7/24, 3/23) show fee endpoints at ~700–1,000ms p50 in this window. A 400ms cold budget cannot succeed regardless of pooling; Run D (1500ms, labeled diagnostic) succeeded 2/5 — budget, not architecture, is the remaining cold-path constraint.
4. **Unmeasured slot skew.** Coalescer counted mismatched keys but not skew magnitude or refetch volume. Phase 6 measures max skew 13–29 slots with 15–17 coherent refetches/run — skew is real, bounded by refetch-to-anchor, and never silently merged.
5. **Revision evidence dropped on refetch.** Coherent-refetch results carried `revision_digest: None` while primary-path results carried digests. Fixed to compute digests identically.
6. **`unclassified` terminal reason.** `required quote account missing from coherent snapshot` matched no classifier rule. Now `snapshot_missing_account` (live: Run B 3×, Run C 2×, 0 `unclassified` in any run).

## 5. RPC Provider Benchmark (Phase A)

Identical sequential workloads per provider, buckets separated by method+batch size, labeled window `2026-12-30T19:38:56Z → 19:41:27Z`, n=5 per bucket, host labels only (`provider-benchmark.json`). Scanner HTTP providers: Helius (primary), Alchemy, Solami.

| Provider | Workload | Success | p50 ms | p95 ms | p99 ms | 429 | 403 | Transport |
|---|---|---|---:|---:|---:|---:|---:|---:|
| helius-rpc | getMultipleAccounts×10 | 5/5 | 4,462 | 8,593 | 8,593 | 0 | 0 | 0 |
| helius-rpc | getMultipleAccounts×50 | 5/5 | 2,385 | 3,073 | 3,073 | 0 | 0 | 0 |
| helius-rpc | getMultipleAccounts×100 | 5/5 | 689 | 867 | 867 | 0 | 0 | 0 |
| helius-rpc | getAccountInfo (Clock) | 5/5 | 628 | 906 | 906 | 0 | 0 | 0 |
| helius-rpc | getRecentPrioritizationFees | 5/5 | 774 | 1,929 | 1,929 | 0 | 0 | 0 |
| helius-rpc | getPriorityFeeEstimate | 5/5 | 1,015 | 3,348 | 3,348 | 0 | 0 | 0 |
| alchemy | getMultipleAccounts×10 | 5/5 | 1,254 | 11,180 | 11,180 | 0 | 0 | 0 |
| alchemy | getMultipleAccounts×50 | 5/5 | 10,526 | 13,579 | 13,579 | 0 | 0 | 0 |
| alchemy | getMultipleAccounts×100 | 5/5 | 939 | 1,196 | 1,196 | 0 | 0 | 0 |
| alchemy | getAccountInfo (Clock) | 5/5 | 814 | 1,535 | 1,535 | 0 | 0 | 0 |
| alchemy | getRecentPrioritizationFees | 5/5 | 720 | 1,310 | 1,310 | 0 | 0 | 0 |
| solami | getMultipleAccounts×10 | 5/5 | 667 | 1,460 | 1,460 | 0 | 0 | 0 |
| solami | getMultipleAccounts×50 | 5/5 | 575 | 1,249 | 1,249 | 0 | 0 | 0 |
| solami | getMultipleAccounts×100 | 5/5 | 853 | 1,175 | 1,175 | 0 | 0 | 0 |
| solami | getAccountInfo (Clock) | 5/5 | 531 | 1,140 | 1,140 | 0 | 0 | 0 |
| solami | getRecentPrioritizationFees | 5/5 | 716 | 1,088 | 1,088 | 0 | 0 | 0 |

Caveats: n=5/bucket (p99 = max), sequential single-client (no connection reuse across providers), one time window. A first identical window (2 providers, before the Solami key was added to the script) showed the same ordering: fee methods ~680–1,140ms p50, no 429/403/timeout.

**Bottleneck attribution (measured, not guessed):** provider/network latency and provider-side queueing variance. Evidence: (a) success rate 100% with extreme p95/p50 spread *within* the same provider across adjacent buckets (Alchemy ×50 p50 10.5s vs ×100 p50 0.94s) — not client CPU, not batch-size monotonic; (b) scanner-side CPU stages are microseconds (§11); (c) no 429/403 in either window, so throttling/auth is not the active constraint; (d) retry amplification is bounded (attempts/provider defaults, quota buckets) and failure penalties dominate EWMA. The lowest-p50 provider varies by bucket — there is no uniformly fastest provider, which validates keeping primary-pinned + EWMA-fallback selection instead of switching on a single benchmark.

## 6. Provider Selection Decisions

Unchanged, deliberately: configured primary pinned first (keeps HTTP context slot aligned with the primary WS feed), cooled providers filtered, fallbacks ordered by measured EWMA latency (`ordered_snapshot_providers`, `snapshot.rs`). Phase 6 adds `RpcProviderHealth` reporting only (§7). Rationale: benchmark shows bucket-dependent rankings and multi-second variance; aggressive health-based switching would churn providers mid-window and risk incoherent cross-provider views for no measured gain. Provider traffic split in comparable runs (requests issued): Run A Helius 192 / Solami 50 / Alchemy 36 (`total_provider_requests=278`); Run B 184/11/24 (219); Run C 198/14/23 (235).

## 7. Provider Health

Pure derivation (`rpc_provider_health`): cooldown >120s → `Unavailable`; shorter cooldown → `Cooldown`; no latency evidence → `Unavailable`; consecutive transient failures ≥3 or EWMA >4s → `Degraded`; else `Healthy`. Wired into `rpc_singleflight_and_concurrency.per_provider[*]` (`health`, `cooldown_remaining_ms`, `consecutive_transient_failures`, `ewma_latency_ms`, `latency_samples`) plus health-only providers. All three providers reported `degraded` at end of Runs A–C — consistent with failure-penalty EWMA (12s samples) in a failing window; this is reported as-is, not smoothed over. Deterministic transition tests pass (`phase6_rpc_provider_health_transitions_are_deterministic`).

## 8. Slot Coherence Design & Coalescing Effectiveness

Design preserved from Phase 5: key `(pubkey, provider_class=endpoint URL, commitment="processed", min_context_slot, encoding="base64")`, 0ms eager, ≤100-key batches (99+Clock), Clock strictly in-flight-only singleflight (`clock_temporal_cache_enabled=false` verified in all runs). Phase 6 adds per-batch skew `max−min context_slot` telemetry and refetch accounting, and fixes refetch revision digests.

| Metric | Run A (curated) | Run B (targeted) | Run C (targeted) |
|---|---:|---:|---:|
| Account-level requests / unique keys | 13,748 / 8,609 | 10,313 / 8,564 | 11,075 / 8,684 |
| Coalescing hits / partial overlaps | 657 / 61 | 111 / 23 | 361 / 46 |
| Coalescer batch requests | 275 | 216 | 232 |
| Total provider requests (`rpc_efficiency`) | 278 | 219 | 235 |
| `context_slot_mismatch_count` (keys) | 155 | 75 | 267 |
| `slot_skew_max` / avg×100 | 29 / 44 | 15 / 31 | 13 / 30 |
| Coherent refetches (count / keys) | 15 / 278 | 17 / 278 | 16 / 468 |
| `revision_mismatch_count` | 0 | 0 | 2 |
| `missing_account_count` | 76 | 53 | 60 |
| Cancelled consumers (0 upstream poisonings) | 13 | 1 | 7 |

Skew is coerced, never merged: mismatched batches refetch pinned at `min_context_slot=Some(max_slot)` and join only as a single-slot coherent response. No slot-skew limit was raised (`MAX_SLOT_SKEW` untouched); mismatch ⇒ refetch ⇒ fail-closed rejection if still incoherent.

## 9. Priority Fee Architecture (Phase C)

Sources (unchanged set, now class-aware): Helius `getPriorityFeeEstimate` (`accountKeys`, all levels, percentile-selected) first; then per-provider `getRecentPrioritizationFees` with route writable accounts (≤128). Global/unfiltered samples are never used (floor-biased by 0-fee votes).

- **Separation:** background warmpool 2 (2s budget, spawned threads, permit-guarded) ∥ sync pool 2 (gross-positive/probe only, default 400ms, env-clamped ≤2000ms). Total fee concurrency bounded at 4; per-provider token bucket 4 rps unchanged.
- **Cooldowns:** `fee_provider_cooldown_duration` — Transient `clamp(refresh,100ms,1s)·2^(streak−1≤3)` capped `clamp(refresh,5s,30s)`; RateLimited `max(refresh,5s)·2^(streak−1≤3)` capped 60s; Forbidden `max(refresh,30s)` capped 300s; InvalidSample never. Streaks reset on success. Helius HTTP status is now preserved (429/403 classified before cooldown).
- **Retry:** exactly one Helius transient retry, only if remaining budget >150ms, 50ms backoff capped at remaining/4. Observed retries in comparable runs: 0 (first attempts consumed the whole 400ms).
- **Freshness/completeness (unchanged semantics):** freshness = `SCAN_PRIORITY_FEE_REFRESH_MS` (10,000ms in this `.env`); `costs_complete=true` only with live/fresh-cached/budget-capped-fresh observation + configured base/tip + conversion; fallback/stale/unavailable ⇒ `false` with `net_profit_raw=null` downstream. Jito disabled ⇒ `not_applicable`. One immutable `FeeSnapshot` per evaluation (unchanged; sync refresh rebuilds and re-runs sizing, never mutates mid-sizing).
- **Telemetry (new):** `priority_fee_telemetry` in every report + inside `fee_diagnostic_probe`: sync attempts/live/saturated, background spawned/not-started, per-class provider failures, cooldown skips, Helius retries, pool caps, configured sync timeout.

Live results (comparable runs, 400ms default): background refresh completions 22/24/23 with live 3/7/3; sync attempts 5/5/5, live 0/0/0, saturated 0/0/0; faster transient cooldowns produced 34/44/42 cooldown skips (providers frequently in short cooldown during consecutive route evaluations — the window's failure rate, not a new storm: token bucket still bounds attempts at 4 rps/provider).

## 10. Fee Freshness & Completeness Results

| Run | Probe `costs_complete=true` | Probe statuses | Route evaluations `costs_complete=true` |
|---|---|---|---|
| A curated | 0/5 | 5× `provider_unavailable` (2 cooldown, 3 unavailable) | 0 (`fee_incomplete=2` of 2 exact) |
| B targeted | 0/5 | 5× `provider_unavailable` | 0 (`fee_incomplete=13` of 13 exact) |
| C targeted | 0/5 | 5× `provider_unavailable` | 0 (`fee_incomplete=6` of 6 exact) |
| D diagnostic (1500ms, non-comparable) | **2/5** | 2× `budget_capped` (Helius veryHigh; RPC-route-writable-fresh) `costs_complete=true`, 3× `provider_unavailable` | 0 (no gross-positive route triggered sync; `fee_incomplete=3`) |

Fail-closed integrity held everywhere: no fallback/stale sample ever produced `costs_complete=true` (1541-test suite + 0 false completions in 4 runs). Run D proves `costs_complete=true` is legitimately attainable live when (a) the fetch completes inside budget and (b) the sample is fresh — but no gross-positive evaluation existed to consume it, so end-to-end route-level completeness remains **NOT VERIFIED** (same status as Phase 5, now with a proven mechanism).

## 11. Worker / Backpressure Measurements (Phase D)

Worker count unchanged (4). Backpressure is structural and was verified in code + runs:

- Bounded channels: job and result `crossbeam_channel::bounded(configured_quote_queue_capacity())` (`quote_workers.rs:157,163`; `SCAN_QUOTE_QUEUE_CAPACITY=256` in this `.env`, clamped 8–4096). Bounded result channel means a stalled event loop backpressures workers instead of accumulating evaluations.
- Bounded scheduler with per-market fairness, per-DEX in-flight caps, task TTL (`SCAN_QUOTE_TASK_TTL_MS=180000` here; expiry ⇒ `queue_expired`, re-dirty), deferred-retry map for WS-uncertain routes, revision pre-check cancellation in workers (no RPC spent on superseded revisions).
- Observed: `queue_expired=0` in all runs; cancelled 43/10/23 (revision churn); worker utilization 71.4% / 41.8% / 47.6% (busy_ms 530,602 / 342,966 / 397,327 over window) — workers are busy *waiting on RPC*, i.e. utilization measures blocked-on-network time, not CPU saturation.
- Stage split (p50): provider_selection_cpu 1–2µs; snapshot_assembly_cpu 17–21µs; snapshot_validation_cpu 6–27µs; `quote_execution_cpu` 29–37ms; `account_batch_fetch_rpc` 923–1,448ms. **Verdict: RPC-bound.** Queue wait is dominated by RPC service time per job (seconds), not admission. No worker-count change is justified by this evidence; raising workers would only raise concurrent RPC pressure against already-degraded providers.

## 12. Exact Quote Throughput

| Run | Exact quotes | Accepted | Harvested | Stale % | Exact/min (≈120s watch) |
|---|---:|---:|---:|---:|---:|
| A curated | 2 | 6 | 74 | 91.9% | ~1.0 |
| B targeted | 13 | 19 | 40 | 52.5% | ~6.5 |
| C targeted | 6 | 12 | 60 | 80.0% | ~3.0 |
| D diag (non-comparable) | 3 | 6 | 50 | 88.0% | ~1.5 |

Throughput tracks RPC latency window-for-window. No throughput improvement is claimed.

## 13. Phase 4 / 5 / 6 Comparison (required table)

Comparable protocol for P5/P6 rows: 120s watch + 45s drain, 4 workers, `SCAN_SIMULATE=0`, same market scopes. **Windows differ in provider regime** (P4 p50 ~122–158ms; P5 678–1,125ms; P6 923–1,448ms) — latency rows are therefore regime measurements, not pure code effects. P4 lacked key-level coalescing and had no separate harvest accounting.

| Metric | Phase 4 | Phase 5 | Phase 6 |
|---|---:|---:|---:|
| RPC batch-fetch p50 | 122–158ms | 678–1,125ms | 923–1,448ms |
| RPC batch-fetch p95 | ~1,076–1,139ms | 4,521–6,198ms | 5,846–6,487ms |
| RPC batch-fetch p99 | — | — (stage summary p99 in reports) | 7,045–7,819ms |
| Provider requests (A/B/C) | 432 / 315 / — | 337 / 278 / 203 | 278 / 219 / 235 |
| Coalescing hits (A/B/C) | n/a | 733 / 257 / 132 | 657 / 111 / 361 |
| Slot-mismatch refetches (keys; A/B/C) | — | 663 / 43 / 86 | 155 / 75 / 267 keys; 15/17/16 coherent refetch batches (new counting) |
| Stale discard ratio (A/B/C) | 71.2% / 53.3% eq. | 82.8% / 77.9% / 56.7% | 91.9% / 52.5% / 80.0% |
| Fee probe success (400ms) | — | 0/15 (saturation+cooldown) | 0/15 (all real-attempt `provider_unavailable`; saturation 0) |
| Live fee freshness (bg live) | mixed | 12/25, 15/33, 4/16 | 3/22, 7/24, 3/23 refreshes |
| `costs_complete=true` (routes) | 0 | 0 | 0 (probe-only true in non-comparable Run D: 2/5) |
| Exact quotes (A/B/C) | 34 / 49 eval-counted | 7 / 12 / 9 | 2 / 13 / 6 |
| Gross-positive | 0 | 0 | 0 |
| Net-positive | 0 | 0 | 0 |
| Exact throughput/min | ~17 / ~24.5 (P4 counting) | 3.5 / 6.0 / 4.5 | ~1.0 / ~6.5 / ~3.0 |

Honest read: P6 total provider requests fell in A (−17.5% vs P5-A) and B (−21.2% vs P5-B) and rose in C (+15.8% vs P5-C), under a *worse* latency regime; coalescing hit totals are comparable (1,129 vs 1,122). No latency or throughput improvement is claimed — the measured regime change dominates. What *is* proven new: fee saturation eliminated, class-aware cooldowns, skew/refetch/health observability, `snapshot_missing_account` classification, refetch digests.

## 14. Test Results

```
cargo fmt --all -- --check                                  PASS (exit 0)
cargo clippy --workspace --all-targets -- -D warnings       PASS (exit 0)
cargo test --workspace --quiet                              PASS (exit 0)
cargo build --release -p bot --bin scan_multi               PASS (exit 0)
```

Workspace: **1,541 passed, 0 failed, 2 ignored** (Phase 5 baseline 1,539 + 2 new Phase-6 test functions; classifier cases added inside an existing test). New deterministic tests: `phase6_fee_cooldown_classes_backoff_retry_and_pool_separation` (429/403/transient classification, bounded exponential cooldowns per class incl. caps, retry predicate, sync-timeout clamping/default-400 preservation, sync-vs-background pool separation on isolated states), `phase6_rpc_provider_health_transitions_are_deterministic` (all four health states + sticky-degraded inputs), coalescer skew/refetch assertions in the existing mismatch test, `snapshot_missing_account` classifier cases. Existing Phase-5 coverage preserved (pricing 30+, coalescer, lifecycle invariants, Token-2022 stage-0). Logs: `fmt-check.log`, `clippy.log`, `workspace-test.log`, `release-build.log`.

## 15. Shadow Run Results

Protocol per run: release binary, process env forced `APP_MODE=shadow, CONFIG_PROFILE=shadow, ENABLE_LIVE_SUBMIT=false, SIGNER_BACKEND=disabled, SOLANA_CLUSTER=mainnet-beta, SCAN_SIMULATE=0, SCAN_WATCH_SECONDS=120, SCAN_FINAL_DRAIN_TIMEOUT_SECONDS=45, SCAN_FEE_DIAGNOSTIC_PROBE=1`, sync timeout at the 400ms default (env removed to guarantee parity). All exits 0. Stage-0 identical across runs: discovered 10,664; mints 7,899 (Token-2022 classified 3,210); rejected-by-extension 1,406; eligible 9,258; monitored 140 (curated) / 9,258 (targeted).

| Run | Window (UTC) | Elapsed | Exact | Gross+ | Net+ | Invariants | Monitored |
|---|---|---:|---:|---:|---:|---|---:|
| A curated | 20:10:06 → ~20:15:47 | 340.4s | 2 | 0 | 0 | hold | 140 |
| B targeted | 20:16:16 → ~20:21:32 | 316.1s | 13 | 0 | 0 | hold | 9,258 |
| C targeted | 20:21:48 → ~20:26:47 | 298.4s | 6 | 0 | 0 | hold | 9,258 |
| D diag-sync1500 (non-comparable) | ~20:35 → ~20:40 | 260.5s | 3 | 0 | 0 | hold | 140 |

Terminal reasons prove the classifier fix live: A `{fee_incomplete:2, insufficient_liquidity:1, marginal_spread:1, price_impact_limit_exceeded:2, stale_discarded:68}`, B `{…, snapshot_missing_account:3, …}`, C `{…, snapshot_missing_account:2, …}` — zero `unclassified` in any run (Phase 5 had 1/run in B/C). `FeeIncomplete` was never counted as `NetUnprofitable` (lifecycle separates them; `net_unprofitable=0`, `fee_incomplete=exact_quote_completed` in all comparable runs). Sanitized artifacts passed the secret scan (0 hits).

## 16. Known Limitations

1. **Provider regime dominates everything.** In degraded windows (p50 ≥700ms), cold fee probes at 400ms and most snapshot freshness windows cannot succeed; Phase 6 removes self-inflicted saturation/cooldown pathologies but cannot repeal RTT. A staked/QoS endpoint or provider-side latency recovery is an infrastructure prerequisite, not a code fix.
2. **Fee cache key = exact writable set.** Background live observations only complete *identical* future route evaluations within freshness; near-repeat sets with one different writable account miss. No approximate/generic fee reuse was introduced (would weaken candidate-specificity).
3. **Health `degraded` stickiness.** The 12s failure-penalty EWMA keeps a provider `degraded` long after isolated failures; health is end-of-run observability, not a routing signal (by design — see §6).
4. **Benchmark n=5/bucket.** p99 equals max; rankings are directional. Alchemy ×50 anomaly (p50 10.5s) was observed once and not re-measured in-window; treated as queueing variance evidence, not a provider verdict.
5. **Coalescer queue-wait metric** still measures post-leader wait (≈0 for leaders); retained from Phase 5 semantics, not reinterpreted.
6. **Run D is diagnostic only** (1500ms budget, curated scope): its 2/5 `costs_complete=true` probes must not be read as comparable-run improvement.

## 17. Remaining Blockers

1. Live `costs_complete=true` on an actual gross-positive evaluation: unproven (needs a gross-positive route *and* a fresh fee sample inside budget — background-warmed cache hit is the realistic path at 400ms, or an operator-approved larger sync budget measured against a healthy provider).
2. Provider latency/freshness at the required level (sub-400ms fee RTT, sub-slot snapshot RTT) — external dependency (staked/QoS RPC or provider recovery).
3. Zero profitable opportunities observed across Phase 4/5/6 — no simulation candidate exists; simulation remains unjustified without (1) plus a real gross-positive signal and separate explicit approval.
4. End-to-end live TransferHook settlement, simulation, signing, landing: all still `NOT VERIFIED` by design (prohibited in shadow).

## 18. Readiness Matrix (separated — no layer inherits another's PASS)

| Layer | Verdict | Evidence |
|---|---|---|
| Market discovery readiness | **PASS (shadow scope)** | 10,664 discovered, stage-0 funnel identical across A–D; curated 140 / targeted 9,258 monitored |
| Token-2022 safety readiness | **PASS (shadow)** | 1,406 pools rejected Stage-0 incl. all WSOL/PUMP, ANT/USDC, NVDAx/SOL; 55/55 arb-pool-filter tests |
| RPC reliability | **PARTIAL → FAIL (window)** | Mechanics hardened (health, class cooldowns, pools); measured service itself degraded (p50 0.9–1.4s, tails 6–8s). Blocker is external |
| Snapshot consistency | **PASS (mechanics)** | Zero incoherent consumptions; skew/refetch counted; Clock `clock_temporal_cache_enabled=false`; invariants hold A–D |
| Quote correctness | **PASS (offline + shadow)** | 1,541 tests; exact quotes fail-closed (`fee_incomplete` ≠ negative); no manufactured positives |
| Fee completeness | **PARTIAL** | Fail-closed integrity PASS; separated sync pool proven (Run D 2/5 true); comparable-run live completion FAIL at 400ms vs ~1s RTT |
| Gross profitability evidence | **FAIL (none observed)** | 0 gross-positive across P4/P5/P6 comparable runs |
| Net profitability evidence | **FAIL (none observed)** | 0 net-positive; no `costs_complete=true` route evaluation in comparable runs |
| Transaction builder readiness | **PASS (offline)** | arb-tx deterministic tests green in workspace suite; live composition NOT VERIFIED (prohibited) |
| Simulation readiness | **FAIL / NOT JUSTIFIED** | `SCAN_SIMULATE=0`; requires gross-positive + fresh complete fees + separate approval |
| Mainnet submission readiness | **NOT READY** | Submission/signing prohibited and untested; no positive EV evidence |

## 19. Final Engineering Decision (explicit answers)

1. **Is RPC performance improved against Phase 5?** **No.** Batch-fetch p50/p95 were worse in the Phase 6 windows (923–1,448ms / 5,846–6,487ms vs 678–1,125ms / 4,521–6,198ms) under a further-degraded provider regime; windows are labeled and not code-attributed. Provider *request counts* fell in A/B and rose in C.
2. **Is snapshot coherence proven?** **Yes (mechanics).** Zero incoherent snapshots consumed across A–D; skew measured (max 29 slots) and coerced via same-slot refetch; Clock never temporally cached; lifecycle invariants hold.
3. **Are redundant provider requests reduced?** **Comparable, not proven better.** Coalescing hits 657/111/361 (total 1,129 vs Phase 5's 1,122); total provider requests 278/219/235 vs 337/278/203. Key-level sharing works; net counts are window-dominated.
4. **Does Priority Fee collection work with live fresh observations?** **Partially.** Background collection works live (3–7 live per run of 22–24 completions; Run D sync 2 live). Cold sync at 400ms does not complete against ~700–1,000ms RTT. The *pipeline* (separation, classification, cooldowns, telemetry) works; the *budget vs RTT* does not.
5. **Can the system legitimately produce `costs_complete=true`?** **Yes, mechanism proven; route-level live instance still NOT VERIFIED.** Run D probes: 2/5 `costs_complete=true` on fresh live samples (incl. budget-capped), 0 false completions anywhere. No gross-positive evaluation consumed one in comparable runs.
6. **CPU-bound or RPC-bound?** **RPC-bound**, decisively: quote CPU p50 29–37ms and assembly/validation in microseconds vs batch-fetch p50 923–1,448ms (§11).
7. **Did exact quote throughput improve?** **No.** 2/13/6 vs Phase 5's 7/12/9 under worse latency; no improvement claimed.
8. **Any Gross-Positive opportunities?** **No (0 in A–D).**
9. **Any Net-Positive opportunities?** **No (0 in A–D).**
10. **Is Simulation justified?** **No.** Requires a real gross-positive signal plus legitimately complete fresh fees and a separate explicit approval — none present.
11. **Is Mainnet submission ready?** **No.**

**Final safety decision:** Live defaults unchanged (`SCAN_SIMULATE=0` forced, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`). Phase 6 proves the fee/snapshot *machinery* is correct and observable; the remaining blockers are external provider latency and the absence of any profitable opportunity. Do not enable simulation, signing, or submission on this evidence.

---

*Evidence index: `artifacts/phase6-20261230/provider-benchmark.json`, `shadow-run-metadata.json`, `comparison-extract.json`, `comparison-summary.txt`, `run{A,B,C,D}-*-report.json` (+ scrubbed stdout/stderr), `workspace-test.log`, `clippy.log`, `fmt-check.log`, `release-build.log`. Baseline reports: `docs/reports/PHASE-5-...md`, `PHASE-4-...md`, `PHASE-3-...md`.*
