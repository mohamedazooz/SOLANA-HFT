# SOLANA-HFT — Phase 18 Report: Opportunity Quality, Capture Prioritization & Forensic Recording Overhaul

## 1. Executive Verdict

**`NO PROFITABLE OPPORTUNITY PROVEN`** *(Engineering, Capture & Recording gates: **PASS**; Profitability gate: **NOT REACHED**.)*

- **Exact quotes completed quadrupled (`4.04×`):** **`26` (Phase 17) → `105` (Phase 18)** (`19 / 51 / 35`). Harvested rose **`151 → 483 (+219.9%)`**, accepted rose **`85 (56.3%) → 369 (76.4%, +20.1 pp)`**, stale rate dropped **`43.7% → 23.6% (−20.1 pp)`**, and `ExactQuoteSpanGuard` closed **`304 / 304 (100.0%)`** (`48/48`, `144/144`, `112/112`).
- **Run A cooldown storm eliminated:** Adding `all_fee_providers_in_cooldown()` gating + exponential backoff (`3s → 30s`) cut `runA-curated` elapsed time **`461.5s → 186.0s (−59.7%)`**, slashed `provider_cooldown_skips` **`1,015 → 117 (−88.5%)`**, slashed `fee_prewarm_failed` **`277 → 35 (−87.4%)`**, and boosted total cache-updating refreshes **`773 → 1,249` (`141 / 606 / 502`; Run C `502/502 = 100.0%`, `0` failed)**.
- **3-hop starvation fixed in scheduler (`2.0×` live certified quotes):** Enforcing the reserved 30% 3-hop budget inside `QuoteScheduler::pop_next()` doubled certified 3-hop quotes **`4 → 8` (`3 / 4 / 1`)**, eliminating Run C's `0`-quote starvation (`consumed/enqueued`: **`3/3` in A, `4/10` in B, `1/2` in C** vs Phase 17 Run C `0/8`).
- **Durable forensic JSONL opportunity recording live (`483 / 483`):** New bounded, non-blocking `OpportunityRecorder` (`opportunity_event.v1`) wrote **`54 / 249 / 180` (`483` total)** events with **`0` dropped, `0` write errors, `degraded = false`**, plus live deterministic `replay_events()` output inside every report JSON.
- **Negative account cache saves jumped `3.87×`:** **`15` (Phase 17) → `58` (Phase 18)** (`1 / 35 / 22`) redundant RPC recovery attempts eliminated.
- **Profitability:** **`0` gross-positive, `0` net-positive** across all `105` completed exact quotes (best gross: **`−145` lamports** in Run B; Run A `−436`, Run C `−264`; `SCAN_SIMULATE=0`).

**Date:** 2026-12-31
**Branch / HEAD:** `feat/phase4-phase5-20261230` @ `a23ecd78503c9881d85b6804f0169dd82d8af523` (all pre-existing uncommitted work preserved; zero `git reset`, `git clean`, `commit`, or `push`)
**Safety Posture:** `APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `SCAN_SIMULATE=0`, `MAX_SLOT_SKEW=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta` (`.env` untouched; overrides passed via process env only)
**Artifacts:** [`artifacts/phase18-opportunity-quality-capture-recording-20261231/`](../../artifacts/phase18-opportunity-quality-capture-recording-20261231)

---

## 2. Initial Git State & Exact Changed Files

All pre-existing uncommitted changes from prior phases were preserved intact.

**Phase 18 files added/modified:**
- **New:** [`apps/bot/src/scanner/scan_multi/opportunity_recorder.rs`](../../apps/bot/src/scanner/scan_multi/opportunity_recorder.rs) — bounded non-blocking `OpportunityRecorder` (`sync_channel::try_send`, `opportunity_event.v1` JSONL schema, stable FNV-1a `route_id` & per-observation `opportunity_id`, monotonic `seq`, UTC `unix_ns`, explicit `dropped_full`/`dropped_disconnected` accounting, graceful `flush_and_shutdown()`), deterministic `replay_events()` & `read_events_jsonl()`, and 3 unit tests.
- [`apps/bot/src/scanner/scan_multi/pricing.rs`](../../apps/bot/src/scanner/scan_multi/pricing.rs) — added `all_fee_providers_in_cooldown()`, `proactive_refresh_backoff_ms()` (`3s → 6s → 12s → 24s → 30s`), `current_unix_ms()`, cooldown-storm guard in both `schedule_proactive_fee_refreshes()` and the FIFO worker loop, telemetry counters (`fee_refresh_cooldown_skipped`, `fee_refresh_backoff_skipped`, `fee_refresh_consecutive_cooldowns`), and unit test `phase18_proactive_fee_refresh_cooldown_backoff_and_all_provider_guard`.
- [`apps/bot/src/scanner/scan_multi/run/scheduler.rs`](../../apps/bot/src/scanner/scan_multi/run/scheduler.rs) — enforced the reserved 30% 3-hop fair budget inside `pop_next()` (without bypassing `TIER_NEAR_PROFIT_REFRESH`, per-family caps, TTL, or revision checks) and added unit test `phase18_three_hop_fair_budget_prevents_starvation`.
- [`apps/bot/src/scanner/scan_multi/mod.rs`](../../apps/bot/src/scanner/scan_multi/mod.rs) — registered `mod opportunity_recorder;`.
- [`apps/bot/src/scanner/scan_multi/run/entry.rs`](../../apps/bot/src/scanner/scan_multi/run/entry.rs) — wired `OpportunityRecorder::from_env()` into harvested accepted/stale paths, flushed on shutdown, and emitted both `opportunity_recorder` and live `opportunity_replay` into report JSON.

---

## 3. Pipeline Architecture Map (Audit Summary)

`WS account ingestion` → `AccountStore` versioning & negative-cache invalidation → `route_monitor_keys` dependency-aware dirty marking → `spot_filter` (`10 bps` default tolerance) → `QuoteScheduler` (per-family cap, anti-monopoly fairness, **Phase 18 enforced 70/30 2-hop/3-hop budget**) → bounded `QuoteWorkerPool` → immutable snapshot capture (`max_slot_skew = 0`) → `ExactQuoteSpanGuard` certification → `arb-strategy` exact quote & optimizer (`WSOL → DEX A → ... → WSOL`, checked integer math) → Fee Oracle FIFO cache (cooldown-gated proactive refresh) → `OpportunityRecorder` (non-blocking JSONL) → `replay_events()` & report JSON.

**Actual measured bottlenecks (Run A / B / C):**
1. **Scheduler queue wait** (`p50 = 1.34s / 6.04s / 3.55s`, `p95 = 38.0s / 45.3s / 25.1s`) — much larger than snapshot capture (`p50 = 151–605 µs`) or certification (`p50 = 5–9 µs`).
2. **Exact quote duration** (`p50 = 59.3ms / 42.4ms / 58.9ms`, `p95 = 852ms / 356ms / 442ms`).
3. **Fee completeness on non-prewarmed / expired routes:** `0` fee-complete events recorded at exact-quote time (`fee_oracle_cache_expired`: `16 / 51 / 44`, `misses`: `34 / 89 / 71`).

---

## 4. Phase 17 vs Phase 18 Comparison (3× `120s watch + 45s drain`, `exit=0`)

| Metric (A+B+C aggregate) | Phase 17 | **Phase 18** | Delta |
|---|---:|---:|---:|
| Candidates (`A / B / C`) | `65 / 150 / 146` (361) | `58 / 154 / 151` (363) | +0.6% (comparable) |
| Harvested | 151 (`17 / 61 / 73`) | **`483` (`54 / 249 / 180`)** | **3.20×** |
| Accepted | 85 (`56.3%`) | **`369` (`76.4%`)** | **+20.1 pp** |
| Stale discarded | 66 (`43.7%`) | **`114` (`23.6%`)** | **−20.1 pp** |
| **Exact quotes completed** | 26 (`4 / 8 / 14`) | **`105` (`19 / 51 / 35`)** | **4.04×** |
| `ExactQuoteSpanGuard` closed | `85 / 85` (`100%`) | **`304 / 304` (`100%`)** | preserved |
| **3-hop certified quotes** | `4` (`3 / 1 / 0`) | **`8` (`3 / 4 / 1`)** | **2.00× (0 starved)** |
| `runA-curated` elapsed | `461.5s` | **`186.0s`** | **−59.7%** |
| `runA` `provider_cooldown_skips` | `1,015` | **`117`** | **−88.5%** |
| `runA` `fee_prewarm_failed` | `277` | **`35`** | **−87.4%** |
| Fee refreshes completed & cache upd | `773` (`37 / 394 / 342`) | **`1,249` (`141 / 606 / 502`)** | **+61.6%** |
| Negative cache recovery saves | `15` (`0 / 8 / 7`) | **`58` (`1 / 35 / 22`)** | **3.87×** |
| Opportunity JSONL events written | n/a | **`483` (`0` dropped)** | **new, 0% loss** |
| Slot stall warnings / unclassified | `0 / 0` | **`0 / 0`** | clean |
| Gross+ / Net+ | `0 / 0` | **`0 / 0`** | none proven |
| Best gross (lamports) | `−2,934` (Run A) | **`−145` (Run B)** | closer, no edge |

---

## 5. Per-Run Phase 18 Results & Funnel

| Metric | `runA-curated` | `runB-targeted` | `runC-targeted` |
|---|---:|---:|---:|
| Elapsed / Exit | **186.0s / 0** | 230.4s / 0 | 212.2s / 0 |
| Monitored pools / Candidates (`2h / 3h`) | 140 / 58 (`56 / 2`) | 9,258 / 154 (`148 / 6`) | 9,258 / 151 (`145 / 6`) |
| Harvested / Accepted / Stale | 54 / **46** (`85.2%`) / 8 | 249 / **184** (`73.9%`) / 65 | 180 / **139** (`77.2%`) / 41 |
| Exact quotes completed / snapshot rejected | **19** / 27 | **51** / 133 | **35** / 104 |
| `ExactQuoteSpanGuard` (cap/cert/start/comp) | `49 / 48 / 48 / 48` | `144 / 144 / 144 / 144` | `113 / 112 / 112 / 112` |
| **2-hop / 3-hop certified quotes** | **`45 / 3`** | **`140 / 4`** | **`111 / 1`** |
| Scheduler `enqueued` (`2-hop / 3-hop`) | `161 / 3` | `971 / 10` | `469 / 2` |
| Scheduler `consumed` (`2-hop / 3-hop`) | **`55 / 3` (`100%`)** | **`245 / 4` (`40%`)** | **`179 / 1` (`50%`)** |
| Fee pre-warm `completed / failed / cache_upd` | `141 / 35 / 141` | `606 / 1 / 606` | **`502 / 0 / 502`** |
| `fee_refresh_cooldown_skipped / backoff_skipped` | **`48 / 4`** | `0 / 0` | `0 / 0` |
| Fee cache `hits / misses / expired` | `0 / 34 / 16` | `5 / 89 / 51` | `1 / 71 / 44` |
| Negative cache `ins / hits / saved / exp` | `3 / 1 / 1 / 2` | `43 / 35 / 35 / 23` | `33 / 22 / 22 / 16` |
| `opportunity_recorder` (`written / drop / deg`) | **`54 / 0 / false`** | **`249 / 0 / false`** | **`180 / 0 / false`** |
| `capture_p50 / cert_p50 / eq_p50 (µs)` | `605 / 9 / 59,339` | `200 / 7 / 42,362` | `151 / 5 / 58,884` |
| `scheduler_wait_p50 / p95 (µs)` | `1,339,134 / 38,000,414` | `6,038,468 / 45,329,070` | `3,552,149 / 25,129,647` |
| Best gross / p50 / p95 (lamports) | `−436 / −3,853 / −622` | **`−145`** `/ −9,307 / −192` | `−264 / −9,636 / −935` |
| Gross+ / Net+ / Qualified | `0 / 0 / 0` | `0 / 0 / 0` | `0 / 0 / 0` |
| Accounting invariant | **`true`** | **`true`** | **`true`** |

---

## 6. Replay & Missed-Opportunity Classification

Live deterministic replay (`opportunity_replay`) reconstructed all **`483` recorded opportunity events** with zero data loss:
- `runA-curated`: `disappeared_before_quote: 8`, `incomplete_market_data: 19`, `unverifiable: 27`
- `runB-targeted`: `disappeared_before_quote: 65`, `incomplete_market_data: 51`, `unverifiable: 133`
- `runC-targeted`: `disappeared_before_quote: 41`, `incomplete_market_data: 35`, `unverifiable: 104`
- **Aggregate:** `disappeared_before_quote = 114`, `incomplete_market_data = 105`, `unverifiable = 264`, `qualified = 0`.
- Per the Phase 18 rule, **none** of the `unverifiable` or `disappeared_before_quote` records are counted as missed profitable opportunities.

---

## 7. Quality Gates, Tests & Secret Scan

```text
cargo fmt --all -- --check                              exit 0  (PASS)
cargo test -p bot phase18_ --quiet                      5 passed, 0 failed (PASS)
cargo clippy --workspace --all-targets -- -D warnings   exit 0  (PASS, 0 warnings)
cargo test --workspace --quiet                          1,572 passed, 0 failed, 2 ignored (PASS)
cargo build --release -p bot --bin scan_multi           exit 0  (PASS, 4m 41s)
Secret scan (artifacts/phase18-...)                     SECRET_SCAN_HITS: []
```

---

## 8. Machine-Readable Artifacts Produced

- [`opportunity_events.jsonl`](../../artifacts/phase18-opportunity-quality-capture-recording-20261231/opportunity_events.jsonl) (`483` merged `opportunity_event.v1` records)
- [`opportunity_funnel.json`](../../artifacts/phase18-opportunity-quality-capture-recording-20261231/opportunity_funnel.json)
- [`rejection_analysis.json`](../../artifacts/phase18-opportunity-quality-capture-recording-20261231/rejection_analysis.json)
- [`latency_breakdown.json`](../../artifacts/phase18-opportunity-quality-capture-recording-20261231/latency_breakdown.json)
- [`opportunity_quality.json`](../../artifacts/phase18-opportunity-quality-capture-recording-20261231/opportunity_quality.json)
- [`missed_opportunities.json`](../../artifacts/phase18-opportunity-quality-capture-recording-20261231/missed_opportunities.json)
- [`replay_comparison.json`](../../artifacts/phase18-opportunity-quality-capture-recording-20261231/replay_comparison.json)
- [`run_summary.json`](../../artifacts/phase18-opportunity-quality-capture-recording-20261231/run_summary.json)

---

## 9. Remaining Blockers & Evidence-Based Next Actions

1. **Fee completeness gap at exact-quote time (`0` fee-complete events across `105` exact quotes):** The top-16 proactive pre-warm list only covers 16 writable sets, leaving dynamically ranked candidates cold (`misses: 34 / 89 / 71`) or expired (`16 / 51 / 44`). Next lever: trigger proactive fee pre-warming directly from scheduler enqueue for top-ranked candidate writable sets (bounded FIFO, cooldown-gated, zero hot-path blocking).
2. **Scheduler queue wait (`p50 = 1.3s–6.0s`, `p95 = 25s–45s`):** This is now the #1 capture-latency bottleneck (orders of magnitude larger than snapshot capture `151–605 µs`). Next lever: profile queue growth vs worker concurrency and add expiration-risk aging / stale-candidate eviction before dispatch.
3. **No profitable route proven (`best_gross = −145` lamports in Run B):** Keep `MAX_SLOT_SKEW=0`, `SCAN_SIMULATE=0`, and all live-submit safety gates disabled until a gross-positive, fee-complete, net-positive WSOL route is verified.
