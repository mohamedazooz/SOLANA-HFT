# SOLANA-HFT — Phase 15 Report: Fee Oracle Readiness, Missing Account Recovery, Market Discovery & Atomic Profit Verification

## 1. Executive Verdict

**`NO PROFITABLE OPPORTUNITY PROVEN`** *(Pipeline & observability gates: **PASS**; profitability gate: **NOT REACHED**)*

- **Exact root cause of ALL remaining `stale_discarded` proven 100% live:** **`36 / 36 (100.0%)`** across all 3 Mainnet shadow runs were **`snapshot_missing_account`** (`1/1` in Run A, `17/17` in Run B, `18/18` in Run C) — **0** revision-churn discards, **0** slot-incoherence discards, **0** provider-timeout discards.
- **Exact root cause of ALL `fee_incomplete` exact quotes proven 100% live:** **`29 / 30 (96.7%)`** were **`priority_fee_cache_miss`** and **`1 / 30 (3.3%)`** was **`priority_fee_cache_expired`** (`0` `jito_tip_unavailable` because Jito is correctly marked `not_applicable` in shadow mode).
- **Exact quotes completed more than doubled:** **`14` (Phase 14) → `30` (Phase 15) (`2.14×`)**; harvest acceptance rose from **`55.6%` → `70.2%` (`+14.6 pp`)**.
- **Fee Oracle background pre-warming proven safe:** **`6 / 6` (`100.0%`)** spawned pre-warm refreshes completed (`0` failed, `0` hot-path blocking). Telemetry revealed why only 2 routes warmed per startup: `try_begin_background_priority_fee_refresh` drops excess sets when `MAX_CONCURRENT_PRIORITY_FEE_FETCHES = 2` is saturated rather than queuing them (`queued=44, spawned=6`).
- **Profitability:** **`0` gross-positive, `0` net-positive** across all 30 completed exact quotes (best gross = **`−1,276` lamports** in Run A). Zero live transactions were built or simulated (`SCAN_SIMULATE=0`).

**Date:** 2026-12-31
**Branch / HEAD:** `feat/phase4-phase5-20261230` @ `a23ecd78503c9881d85b6804f0169dd82d8af523` (all pre-existing uncommitted work preserved; zero `git reset`, `git clean`, `commit`, or `push`)
**Safety Posture:** `APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `SCAN_SIMULATE=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta` (`.env` untouched)
**Binary:** `target/release/scan_multi.exe` (`11,311,104` bytes)
**Artifacts:** [`artifacts/phase15-opportunity-discovery-20261231/`](../../artifacts/phase15-opportunity-discovery-20261231)

---

## 2. Initial Repository State & Preserved Dirty Tree

All pre-existing modified and untracked files from Phases 5, 6, 7, 8, 8B, Unified Engine, Account Integrity, and Phase 14 were preserved intact. No destructive git commands were executed.

**Phase 15 modified files:**
- [`apps/bot/src/scanner/scan_multi/pricing.rs`](../../apps/bot/src/scanner/scan_multi/pricing.rs) — typed `ExternalCostQuote::typed_incomplete_reasons()`, bounded `prewarm_priority_fee_cache_for_routes()`, 6 `prewarm_*` telemetry atomics, and 2 Phase 15 unit tests.
- [`apps/bot/src/scanner/scan_multi/evaluation.rs`](../../apps/bot/src/scanner/scan_multi/evaluation.rs) — emitted `typed_costs_incomplete_reasons` alongside `costs_incomplete_reasons` in fee snapshot and top-level evaluation JSON.
- [`apps/bot/src/scanner/scan_multi/run/quote_workers.rs`](../../apps/bot/src/scanner/scan_multi/run/quote_workers.rs) — attached canonical `rejection_code: arb_errors::classify_rejection_text(&reason).code` on pre-capture `evaluate_candidate` errors.
- [`apps/bot/src/scanner/scan_multi/run/lifecycle.rs`](../../apps/bot/src/scanner/scan_multi/run/lifecycle.rs) — added `stale_discard_reasons`, `fee_incomplete_reasons`, `note_harvested_stale_with_reason()`, JSON summary exposure, and unit test.
- [`apps/bot/src/scanner/scan_multi/run/entry.rs`](../../apps/bot/src/scanner/scan_multi/run/entry.rs) — invoked Fee Oracle background pre-warming after spot filtering (top 6 three-hop + top 10 two-hop routes) and wired classified stale rejection codes into `HarvestLifecycleAccounting`.

---

## 3. Phase 14 vs Phase 15 Comparison (3× `120s watch + 45s drain`, `exit=0`)

| Metric (A+B+C aggregate) | Phase 14 | **Phase 15** | Delta |
|---|---:|---:|---:|
| Candidates (`A / B / C`) | `55 / 150 / 158` (363) | `48 / 142 / 140` (330) | −9.1% (market window) |
| Harvested | 99 (`8 / 34 / 57`) | **121 (`14 / 64 / 43`)** | +22.2% |
| Accepted | 55 (`55.6%`) | **85 (`70.2%`)** | **+14.6 pp** |
| Stale discarded | 44 (`44.4%`) | **36 (`29.8%`)** | **−14.6 pp** |
| Pre-capture `cancelled` | 0 | **0** | unchanged |
| **Exact quotes completed** | 14 (`4 / 4 / 6`) | **30 (`9 / 11 / 10`)** | **2.14×** |
| Snapshot rejected (certified) | 41 (`4 / 10 / 27`) | 55 (`4 / 36 / 15`) | +34.1% |
| `ExactQuoteSpanGuard` (cap/cert/start/comp) | `51 / 51 / 51 / 51` | **`74 / 74 / 74 / 74`** | **100.0% closed** |
| 2-hop / 3-hop certified quotes | `48 / 3` | `74 / 0` | window variance |
| Fee Oracle `hits / misses / expired` | `7 / 47 / 9` | `1 / 75 / 13` | see §4–§6 |
| Pre-warm `completed / failed` | n/a | **`6 / 0` (`100%`)** | new |
| `accounting` / `lifecycle` invariants | `true / true` | **`true / true`** | all 3 runs |
| Slot stall warnings / unclassified errors | `0 / 0` | **`0 / 0`** | clean |
| Gross-positive / Net-positive | `0 / 0` | **`0 / 0`** | **none proven** |
| Best gross (lamports) | `−221` (Run C) | `−1,276` (Run A) | no edge |

---

## 4. Per-Run Phase 15 Breakdown

| Metric | `runA-curated` | `runB-targeted` | `runC-targeted` |
|---|---:|---:|---:|
| Elapsed / Exit | 198.0s / 0 | 225.3s / 0 | 213.5s / 0 |
| Monitored pools / Candidates | 140 / 48 | 9,258 / 142 | 9,258 / 140 |
| Harvested / Accepted / Stale | 14 / **13** (`92.9%`) / 1 | 64 / **47** (`73.4%`) / 17 | 43 / **25** (`58.1%`) / 18 |
| Accepted by rev / by certified snapshot | 0 / 13 | 19 / 28 | 11 / 14 |
| Exact quote completed / snapshot rejected | **9** / 4 | **11** / 36 | **10** / 15 |
| `ExactQuoteSpanGuard` (cap/cert/start/comp) | `13 / 13 / 13 / 13` | `38 / 38 / 38 / 38` | `23 / 23 / 23 / 23` |
| `rev_advanced` after capture | 18 | 50 | 25 |
| `capture_p50_us` / `cert_p50_us` / `eq_p50_us` | `1,174 / 8 / 137,693` | `136 / 6 / 16,996` | `103 / 4 / 23,059` |
| `total_provider_requests` / `coalescer_batches` | 195 / 192 | 271 / 268 | 205 / 202 |
| `stale_discard_reasons` | `snapshot_missing_account: 1` | `snapshot_missing_account: 17` | `snapshot_missing_account: 18` |
| `fee_incomplete_reasons` | `priority_fee_cache_miss: 9` | `priority_fee_cache_miss: 10`, `priority_fee_cache_expired: 1` | `priority_fee_cache_miss: 10` |
| Pre-warm (`queued / spawned / ok / fail`) | `12 / 2 / 2 / 0` | `16 / 2 / 2 / 0` | `16 / 2 / 2 / 0` |
| `fee_oracle_cache_hits / misses / expired` | `0 / 18 / 0` | `1 / 32 / 10` | `0 / 25 / 3` |
| `background_spawned / background_not_started` | `15 / 15` | `31 / 27` | `23 / 21` |
| `provider_cooldown_skips / transient_failures` | `22 / 3` | `18 / 4` | `23 / 3` |
| `sync_live_observed / sync_attempts` (400ms) | `0 / 5` | `1 / 5` | `0 / 5` |
| Best gross (lamports) | **−1,276** | −2,664 | −156,572 |
| Gross+ / Net+ | `0 / 0` | `0 / 0` | `0 / 0` |

---

## 5. Fee Incomplete & Pre-warming Analysis (Workstream A)

Every incomplete exact quote is now attributed with a typed reason matching the execution path:
- `priority_fee_cache_miss`: **29 / 30 (`96.7%`)**
- `priority_fee_cache_expired`: **1 / 30 (`3.3%`)**
- `jito_tip_unavailable`: **0** (never falsely flagged when Jito bundling is disabled)
- `base_fee_unavailable`, `valuation_unavailable`: **0**

**Why pre-warming only warmed 2 routes per startup:**
`prewarm_priority_fee_cache_for_routes` delegates directly to the existing single-flight `try_begin_background_priority_fee_refresh` pool (`MAX_CONCURRENT_PRIORITY_FEE_FETCHES = 2`). When 12–16 top routes are submitted at startup in a tight loop, the first 2 acquire the permits (and **both succeed 100%: `6/6` across the 3 runs**) while the remaining 10–14 hit the concurrency cap immediately and are counted as `background_not_started` (`63` total across A/B/C) instead of waiting in a bounded FIFO queue.

**Next Fee Oracle fix:** Add a small bounded FIFO queue drained by the 2 background refresh workers (preserving concurrency cap, provider cooldowns, and rate limits) instead of immediately discarding sets when both permits are busy.

---

## 6. Missing Account Recovery & Stale Discard Analysis (Workstream B)

**100.0% attribution achieved across all 3 runs:**
- `runA-curated`: `snapshot_missing_account: 1` (100.0% of stale discards)
- `runB-targeted`: `snapshot_missing_account: 17` (100.0% of stale discards)
- `runC-targeted`: `snapshot_missing_account: 18` (100.0% of stale discards)
- **Aggregate: `36 / 36 (100.0%)` `snapshot_missing_account`.**

Zero stale discards came from `slot_incoherent`, `snapshot_too_old`, `account_integrity_invalid`, or `provider_conflict`. `max_slot_skew=0` remains intact and unrelaxed.

---

## 7. Profitability, Transaction Qualification & Simulation (Workstreams D, E, F)

- **WSOL Sizing & Profit Verification (D):** Existing analytical + bounded exact search + golden refinement preserved unchanged. All 30 completed exact quotes were gross-negative (`best_gross = -1,276` lamports) and fee-incomplete (`costs_complete=false`), so `net_profit_raw` remained `null`.
- **Atomic Kamino Transaction Qualification (E):** Not triggered — `0` candidates satisfied the qualification gate (`gross > 0`, `costs_complete == true`, `net > 0`).
- **Mainnet Read-only Simulation (F):** Not triggered — `SCAN_SIMULATE=0` and zero candidates qualified. No unprofitable candidate was forced through tx construction or simulation.

---

## 8. Quality Gates & Secret Scan

```text
cargo fmt --all -- --check                          exit 0  (PASS)
cargo test -p bot phase15_ --quiet                  3 passed, 0 failed (PASS)
cargo clippy --workspace --all-targets -- -D warnings  exit 0  (PASS)
cargo test --workspace --quiet                      1,559 passed, 0 failed, 2 ignored (PASS)
cargo build --release -p bot --bin scan_multi       exit 0  (PASS, 4m 29s)
Secret scan (artifacts/phase15-opportunity-discovery-20261231/)  SECRET_SCAN_HITS: []
```

*(Note: PowerShell `2>&1 | Tee-Object` wrapped cargo's stderr progress output as `RemoteException`; all commands completed with `Finished` / `test result: ok.` and zero compiler/clippy/test failures.)*

---

## 9. Verification Status Matrix

| Capability | Status |
|---|---|
| Typed `incomplete_reasons` (`priority_fee_cache_miss`, etc.) | **Implemented, Unit-tested, Mainnet shadow-tested** |
| Bounded Fee Oracle pre-warming (`prewarm_priority_fee_cache_for_routes`) | **Implemented, Unit-tested, Mainnet shadow-tested (6/6 ok)** |
| Typed `stale_discard_reasons` & `fee_incomplete_reasons` in `HarvestLifecycleAccounting` | **Implemented, Unit-tested, Mainnet shadow-tested (36/36 attributed)** |
| Pre-capture canonical `rejection_code` in `quote_workers.rs` | **Implemented, Mainnet shadow-tested** |
| Live atomic Kamino transaction build for a profitable candidate | **Not verified (0 qualified candidates)** |
| Mainnet read-only simulation of a profitable candidate | **Not verified (`SCAN_SIMULATE=0`, 0 qualified candidates)** |
| Genuine net-positive WSOL arbitrage opportunity | **NOT PROVEN** |

---

## 10. Remaining Blockers & Single Clear Next Action

1. **Pre-capture `snapshot_missing_account` (`36/36 = 100%` of stale discards):** targeted missing-account recovery fetch (fetching only the missing pubkeys rather than discarding the candidate) is the #1 survival lever.
2. **Fee Oracle pre-warm pool saturation (`queued=44, spawned=6`):** add a bounded FIFO queue drained by the 2 background workers so all top 16 spot-filtered routes warm up in sequence instead of being dropped (`background_not_started = 63`).
3. **No gross-positive route observed:** `0/30` exact quotes were gross-positive (best `−1,276` lamports).

**Next recommended engineering action:** Implement targeted missing-account recovery for `snapshot_missing_account` (preserving `max_slot_skew=0` and immutable snapshots) + a bounded FIFO queue for Fee Oracle pre-warming, then re-run the same 3 comparable Mainnet shadow windows.
