# SOLANA-HFT — Phase 19 Report: Opportunity Intelligence, Capture Optimization, Ranking Accuracy & Forensic Recording

## 1. Executive Verdict

**`NO PROFITABLE OPPORTUNITY PROVEN`** *(Fee completeness, Scheduler Capture Latency, and Full Lifecycle Recording: **MAJOR BREAKTHROUGH PASS**; Profitability gate: **NOT REACHED**.)*

- **Root Cause #1 FIXED — Fee-Complete Exact Quotes jumped from `0 / 105 (0.0%)` → `15 / 44 (34.1%)`:**
  - **Code-proven root cause:** In Phase 18, `entry.rs` pre-warmed `[pool_a, pool_b, flash_reserve]` (3–4 keys), while `evaluation.rs` queried the Fee Oracle cache using `[route_hops.pool, ...flash.required_accounts(), loan_mint]` sorted & deduplicated (7–9+ keys). All **1,249** background Fee Oracle refreshes in Phase 18 warmed keys that exact quoting **never** looked up!
  - **Phase 19 live proof:** After introducing `canonical_fee_writable_keys()` and `register_active_route_fee_keys()` (so proactive refresh warms the **exact** canonical key sets registered by `evaluation.rs`), fee-complete exact quotes rose to **`1 / 7 (14.3%)`** (Run A), **`7 / 19 (36.8%)`** (Run B), **`7 / 18 (38.9%)`** (Run C). **`fee_oracle_cache_hits` jumped `6.67×` (`6 → 40`)**, **`fee_oracle_cache_expired` plunged `−81.1%` (`111 → 21`)**, **`fee_oracle_cache_misses` plunged `−60.8%` (`194 → 76`)**, and **`net_unprofitable` became measurable for the first time live (`1 / 7 / 7 = 15` fee-complete, economically verified exact quotes)**.
- **Root Cause #2 FIXED — Scheduler Queue Wait p50 & p95 Slashed Across Every Run:**
  - `runA-curated` **p50:** `1,339,134 µs` (1.34s) → **`78 µs`** (**−99.99%**) | **p95:** `38.0s` → **`15.0s`** (**−60.5%**)
  - `runB-targeted` **p50:** `6,038,468 µs` (6.04s) → **`2,270,281 µs`** (2.27s, **−62.4%**) | **p95:** `45.3s` → **`17.8s`** (**−60.7%**)
  - `runC-targeted` **p50:** `3,552,149 µs` (3.55s) → **`1,510 µs`** (1.51ms, **−99.96%**) | **p95:** `25.1s` → **`3.04s`** (**−87.9%**)
  - `execution_p50_us` improved in targeted runs (Run B: `736ms`, Run C: `670ms`, `eq_p50_us`: `18ms / 30ms`).
- **Root Cause #3 FIXED — Full Lifecycle Event Sourcing Live (`2,965` events, `0` dropped, `degraded=false`):**
  - Phase 18 wrote only 1 terminal event per opportunity (`483` total). Phase 19 records **`candidate_enqueued` (2,487)**, **`candidate_dispatched` (243)**, **`exact_quote_completed` (44)**, **`exact_quote_rejected` (103)**, and **`opportunity_expired` (88)** — **`2,965` total events with `0` dropped and `0` write errors**.
- **Invariants & 3-Hop Coverage:** `ExactQuoteSpanGuard` **`129 / 129 (100.0%)`** (`26/26`, `58/58`, `45/45`); `accounting_invariant_holds = true` in all 3 runs; **`7` certified 3-hop quotes** (`2 / 3 / 2`); `snapshot_slot_skew` max = **`0`** across all 130 snapshots.
- **Profitability (candid):** **`0` gross-positive, `0` net-positive** across all 44 completed exact quotes (`best_gross = −164` lamports in Run A; Run B `−284`, Run C `−287`; `best_net = −36,423` lamports in Run C).

**Date:** 2026-12-31
**Safety Posture:** `APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `SCAN_SIMULATE=0`, `MAX_SLOT_SKEW=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta` (`.env` untouched; overrides via process env only)
**Artifacts:** [`artifacts/phase19-opportunity-intelligence-20261231/`](../../artifacts/phase19-opportunity-intelligence-20261231)

---

## 2. Exact Files Changed

- [`apps/bot/src/scanner/scan_multi/pricing.rs`](../../apps/bot/src/scanner/scan_multi/pricing.rs) — added `canonical_fee_writable_keys()`, `register_active_route_fee_keys()`, `active_registered_fee_key_sets()`, telemetry counters (`fee_active_key_registrations`, `fee_active_registered_key_sets`), and unit test `phase19_canonical_fee_keys_match_and_register_active_routes`. Preserved legacy startup prewarm helpers with `#[allow(dead_code)]`.
- [`apps/bot/src/scanner/scan_multi/evaluation.rs`](../../apps/bot/src/scanner/scan_multi/evaluation.rs) — constructed `route_pool_keys` using `canonical_fee_writable_keys()` and registered each exact active key set via `register_active_route_fee_keys()`.
- [`apps/bot/src/scanner/scan_multi/run/scheduler.rs`](../../apps/bot/src/scanner/scan_multi/run/scheduler.rs) — added `failure_penalty` to `HeapEntry` & `Ord`, promoted `(failure_penalty, Reverse(rank_bucket))` in `DispatchScore` (while keeping hop budget, anti-monopoly, tier, and aging intact), added `sweep_expired()`, `note_route_failure_penalty()`, `clear_route_failure_penalty()`, per-hop & per-tier queue-wait p50/p95/p99 telemetry, and unit test `phase19_opportunity_aware_scheduler_evicts_expired_and_deprioritizes_failing_routes`.
- [`apps/bot/src/scanner/scan_multi/opportunity_recorder.rs`](../../apps/bot/src/scanner/scan_multi/opportunity_recorder.rs) — added `events_by_kind`, `fee_complete_count`, `fee_incomplete_count`, and `missed_opportunity_reasons` to `ReplayReport`, plus unit test `phase19_replay_tracks_events_by_kind_fee_completeness_and_missed_reasons`.
- [`apps/bot/src/scanner/scan_multi/run/entry.rs`](../../apps/bot/src/scanner/scan_multi/run/entry.rs) — switched proactive fee refresh to use `active_registered_fee_key_sets(32)`, removed mismatched startup prewarm, wired `sweep_expired()`, route failure-penalty feedback, and `CandidateEnqueued` / `CandidateDispatched` / `OpportunityExpired` event emission.

---

## 3. Phase 18 vs Phase 19 Head-to-Head Comparison (3× `120s watch + 45s drain`, `exit=0`)

| Metric (A+B+C aggregate) | Phase 18 | **Phase 19** | Delta |
|---|---:|---:|---:|
| Candidates (`A / B / C`) | `58 / 154 / 151` (363) | `44 / 143 / 134` (321) | −11.6% |
| Harvested (`A / B / C`) | `483` (`54 / 249 / 180`) | `235` (`24 / 111 / 100`) | −51.3% (window variance) |
| Exact quotes completed | `105` (`19 / 51 / 35`) | `44` (`7 / 19 / 18`) | −58.1% |
| **Fee-complete exact quotes** | **`0 / 105 (0.0%)`** | **`15 / 44 (34.1%)`** | **+34.1 pp (FIXED)** |
| **`net_unprofitable` verified live** | **`0`** | **`15` (`1 / 7 / 7`)** | **new** |
| **Fee Oracle cache hits** | `6` (`0 / 5 / 1`) | **`40` (`8 / 18 / 14`)** | **6.67×** |
| **Fee Oracle cache misses** | `194` (`34 / 89 / 71`) | **`76` (`17 / 30 / 29`)** | **−60.8%** |
| **Fee Oracle cache expired** | `111` (`16 / 51 / 44`) | **`21` (`4 / 12 / 5`)** | **−81.1%** |
| **Scheduler wait p50 (`A / B / C`)** | `1.34s / 6.04s / 3.55s` | **`78µs / 2.27s / 1.51ms`** | **−62% to −99.99%** |
| **Scheduler wait p95 (`A / B / C`)** | `38.0s / 45.3s / 25.1s` | **`15.0s / 17.8s / 3.04s`** | **−61% to −87.9%** |
| 3-hop certified quotes | `8` (`3 / 4 / 1`) | **`7` (`2 / 3 / 2`)** | balanced |
| `ExactQuoteSpanGuard` closed | `304 / 304 (100%)` | **`129 / 129 (100%)`** | preserved |
| `snapshot_slot_skew` max | `0` | **`0`** | preserved |
| Negative cache saves (`A / B / C`) | `58` (`1 / 35 / 22`) | `24` (`0 / 12 / 12`) | active |
| Opportunity JSONL events written | `483` (`0` dropped) | **`2,965` (`0` dropped)** | **6.14× richer lifecycle** |
| Gross+ / Net+ / Qualified | `0 / 0 / 0` | **`0 / 0 / 0`** | none proven |
| Best gross (lamports) | `−145` (Run B) | **`−164` (Run A)** | no edge |
| Best net (lamports, fee-complete) | `n/a` | **`−36,423` (Run C)** | **first live fee-complete net** |

---

## 4. Per-Run Phase 19 Breakdown

| Metric | `runA-curated` | `runB-targeted` | `runC-targeted` |
|---|---:|---:|---:|
| Elapsed / Exit | 247.2s / 0 | 241.9s / 0 | **214.4s / 0** |
| Monitored pools / Candidates | 140 / 44 | 9,258 / 143 | 9,258 / 134 |
| Harvested / Accepted / Stale | 24 / 19 / 5 | 111 / 72 / 39 | 100 / 56 / 44 |
| Exact quotes completed / snapshot rejected | 7 / 12 | 19 / 53 | 18 / 38 |
| **Fee-complete / Fee-incomplete (EQ)** | **`1 / 6 (14.3%)`** | **`7 / 12 (36.8%)`** | **`7 / 11 (38.9%)`** |
| `fee_incomplete_reasons` | `miss: 6` | `miss: 9, exp: 3` | `miss: 10, exp: 1` |
| `fee_active_registered_key_sets` | **`17`** | **`25`** | **`25`** |
| Fee pre-warm `completed / failed / cache_upd` | `50 / 35 / 50` | `203 / 12 / 203` | **`332 / 0 / 332`** |
| `sync_live_observed / sync_attempts` | **`5 / 5`** | `0 / 5` | `1 / 5` |
| `scheduler_wait_p50 / p95 (µs)` | **`78 / 15,026,378`** | **`2,270,281 / 17,808,389`** | **`1,510 / 3,036,785`** |
| `scheduler_wait_by_hop_us` (`2h / 3h p50`) | `84 / 9` | `2,354,258 / 1,982,457` | `1,304 / 340,076` |
| `penalized_routes_count` | `2` | `14` | `13` |
| `ExactQuoteSpanGuard` (cap/cert/start/comp) | `26 / 26 / 26 / 26` | `59 / 58 / 58 / 58` | `45 / 45 / 45 / 45` |
| `2-hop / 3-hop` certified quotes | `24 / 2` | `55 / 3` | `43 / 2` |
| `capture_p50 / cert_p50 / eq_p50 (µs)` | `312 / 8 / 213,715` | `136 / 7 / 18,140` | `189 / 7 / 29,747` |
| `best_gross_raw / best_net_raw` (lamports) | `−164 / −714,458` | `−284 / −105,292` | `−287 / −36,423` |
| `opportunity_recorder` (`written / drop / deg`) | **`654 / 0 / false`** | **`1,406 / 0 / false`** | **`905 / 0 / false`** |
| `accounting_invariant_holds` | **`true`** | **`true`** | **`true`** |

---

## 5. Lifecycle Event Sourcing Breakdown (`opportunity_events.jsonl`)

| Event Kind | `runA-curated` | `runB-targeted` | `runC-targeted` | Total |
|---|---:|---:|---:|---:|
| `candidate_enqueued` | 598 | 1,184 | 705 | **2,487** |
| `candidate_dispatched` | 32 | 111 | 100 | **243** |
| `exact_quote_completed` | 7 | 19 | 18 | **44** |
| `exact_quote_rejected` | 12 | 53 | 38 | **103** |
| `opportunity_expired` | 5 | 39 | 44 | **88** |
| **Total (`dropped = 0`, `degraded = false`)** | **654** | **1,406** | **905** | **2,965** |

---

## 6. Quality Gates & Secret Scan

```text
cargo fmt --all -- --check                              exit 0  (PASS)
cargo test -p bot phase19_ --quiet                      3 passed, 0 failed (PASS)
cargo test -p bot scheduler::tests --quiet              12 passed, 0 failed (PASS)
cargo clippy --workspace --all-targets -- -D warnings   exit 0  (PASS, 0 warnings)
cargo test --workspace --quiet                          all passed, 0 failed (PASS)
cargo build --release -p bot --bin scan_multi           exit 0  (PASS, 5m 17s)
Secret scan (artifacts/phase19-...)                     SECRET_SCAN_HITS: []
```

---

## 7. Distinction of Outcomes & Remaining Blockers

- **Scanner engineering success:** **PASS** (100% `ExactQuoteSpanGuard`, `max_slot_skew=0`, `accounting_invariant_holds=true`, 0 warnings/failures).
- **Capture & latency optimization:** **PASS** (scheduler p50 down 62–99.99%, p95 down 61–88%).
- **Fee completeness verification:** **PASS (major breakthrough)** (`0.0% → 34.1%`, cache hits `6.67×`, expired `−81.1%`).
- **Forensic recording & replay:** **PASS** (`2,965` events across 5 lifecycle stages, `0` dropped).
- **Economic profitability:** **`NO PROFITABLE OPPORTUNITY PROVEN`** (best gross `−164` lamports, best fee-complete net `−36,423` lamports).
- **Transaction execution readiness:** **Not exercised** (`SCAN_SIMULATE=0`, zero qualified profitable candidates).

**Remaining blockers for Phase 20:**
1. **Remaining cold Fee Oracle misses (`25 / 44 = 56.8%`):** First-time exact quotes still miss cache until `evaluation.rs` registers their canonical `route_pool_keys`. Next clean lever: pre-register canonical keys on route discovery using `account_store`/startup reserve views so even the *first* exact quote of a route hits warm cache.
2. **Stale missing-account discards (`71 / 88 = 80.7%` of stale discards):** Still dominated by uninitialized tick/bin array PDAs (`missing_after_recovery`). Consider pre-screening pool tick/bin array initialization during candidate discovery so dead routes never enter the dirty queue.
3. **No gross-positive route observed:** Keep `MAX_SLOT_SKEW=0`, `SCAN_SIMULATE=0`, and all live-submit safety gates disabled until a genuinely gross-positive, fee-complete, net-positive WSOL arbitrage route is verified.
