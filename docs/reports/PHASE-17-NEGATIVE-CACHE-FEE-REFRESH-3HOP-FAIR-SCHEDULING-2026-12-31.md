# SOLANA-HFT — Phase 17 Report: Negative Account Quarantine, Proactive Fee Oracle Refresh & 3-Hop Fair Scheduling

## 1. Executive Verdict

**`NO PROFITABLE OPPORTUNITY PROVEN`** *(Engineering gates: **PASS** with one candid Run A cooldown-storm defect documented for Phase 18; Profitability: **NOT REACHED**.)*

- **Workstream A — Negative Account Quarantine (LIVE PASS):** Quarantined **`32`** confirmed `missing_after_recovery` accounts (`2 / 15 / 15`), achieved **`15` cache hits** (`0 / 8 / 7`, **`24–28%` hit rate in targeted runs**), saved **`15` redundant RPC recovery attempts**, expired **`13`** cleanly at the 30s TTL, and cut total recovery calls **−48.1%** (`79` in Phase 16 → **`41`** in Phase 17).
- **Workstream B — Proactive Fee Oracle TTL Refresh (LIVE PASS in B/C, cooldown-storm defect caught in A):** Completed **`773`** cache-updating refreshes (`37 / 394 / 342` vs **`46`** in Phase 16). In `runC-targeted`: **`342 / 345 (99.1%)` completed, `0` failed, `0` cooldown skips, `5 / 5 (100%)` `sync_live_observed`, and `fee_oracle_cache_expired` slashed `34 → 3 (−91.2%)`**. In `runA-curated`, proactive refresh ran every `1s` without checking active provider cooldown, triggering `fee_prewarm_failed = 277` and `provider_cooldown_skips = 1,015` (elapsed `461.5s`, `sync_live_observed = 0/5`).
- **Workstream C — 3-Hop Fair Scheduling & Funnel (LIVE PASS):** Certified **`4` three-hop quotes** (`3 / 1 / 0` — **first-ever live 3-hop certified quotes in curated Run A**) vs **`0`** in Phase 15 and **`0`** in Phase 16.
- **Profitability:** **`0` gross-positive, `0` net-positive** across all `26` completed exact quotes (Run A best gross `−2,934` lamports; `SCAN_SIMULATE=0`).

**Date:** 2026-12-31
**Branch / HEAD:** `feat/phase4-phase5-20261230` @ `a23ecd78503c9881d85b6804f0169dd82d8af523` (all pre-existing uncommitted work preserved; zero `git reset`, `git clean`, `commit`, or `push`)
**Safety Posture:** `APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `SCAN_SIMULATE=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta` (`.env` untouched)
**Binary:** `target/release/scan_multi.exe` (`11,390,976` bytes)
**Artifacts:** [`artifacts/phase17-negative-cache-fee-refresh-3hop-20261231/`](../../artifacts/phase17-negative-cache-fee-refresh-3hop-20261231)

---

## 2. Initial Git State & Exact Changed Files

All pre-existing dirty-tree changes (38 files from prior phases) were preserved intact.

**Phase 17 modified files:**
- [`apps/bot/src/scanner/scan_multi/recovery.rs`](../../apps/bot/src/scanner/scan_multi/recovery.rs) — added `NegativeAccountReason` (11 typed variants, only confirmed absence cacheable), `NegativeAccountEntry`, `NegativeAccountCache` (`SCAN_NEGATIVE_ACCOUNT_TTL_MS=30000`, `SCAN_NEGATIVE_ACCOUNT_MAX_ENTRIES=10000`, slot-aware invalidation preventing older HTTP absence from overriding newer WS/RPC data), full telemetry summary, and 3 unit tests.
- [`apps/bot/src/scanner/scan_multi/evaluation.rs`](../../apps/bot/src/scanner/scan_multi/evaluation.rs) — checked `global_negative_cache()` before recovery (suppressing redundant RPC calls and tracking `recovery_attempts_saved`), inserted confirmed `missing_after_recovery` keys, and invalidated on fresh RPC account data.
- [`apps/bot/src/scanner/scan_multi/pricing.rs`](../../apps/bot/src/scanner/scan_multi/pricing.rs) — added `should_proactively_refresh_fee_entry()`, `schedule_proactive_fee_refreshes()` (`SCAN_FEE_CACHE_TTL_MS=5000`, `SCAN_FEE_REFRESH_BEFORE_EXPIRY_MS=1500`, `SCAN_FEE_REFRESH_JITTER_MS=250`), Phase 17 telemetry counters (`fee_refresh_*`, `fee_cache_*_at_exact_quote`), and unit test.
- [`apps/bot/src/scanner/scan_multi/run/scheduler.rs`](../../apps/bot/src/scanner/scan_multi/run/scheduler.rs) — added `70/30` per-hop budget tracking (`SCAN_SCHEDULER_2HOP_BUDGET_PCT=70`), `enqueued_by_hop`, `consumed_by_hop`, `borrowed_capacity_by_hop` exposed in `QuoteScheduler::summary()`.
- [`apps/bot/src/scanner/scan_multi/run/entry.rs`](../../apps/bot/src/scanner/scan_multi/run/entry.rs) — invalidated negative cache on valid applied `FeedEvent::Account` and `FeedEvent::AccountBatch` updates (`update.slot`), ran proactive fee refresh every `1,000ms` in the watch loop, and exposed `negative_account_cache` and `route_funnel_by_hop_count` in report JSON.

---

## 3. Phase 16 vs Phase 17 Comparison (3× `120s watch + 45s drain`, `exit=0`)

| Metric (A+B+C aggregate) | Phase 16 | **Phase 17** | Delta |
|---|---:|---:|---:|
| Candidates (`A / B / C`) | `47 / 141 / 140` (328) | `65 / 150 / 146` (361) | +10.1% |
| Harvested | 205 | 151 (`17 / 61 / 73`) | −26.3% |
| Accepted | 164 (`80.0%`) | 85 (`56.3%`) | −23.7 pp |
| Stale discarded | 41 (`20.0%`) | 66 (`43.7%`) | +23.7 pp |
| Exact quotes completed | 46 | 26 (`4 / 8 / 14`) | −43.5% |
| `ExactQuoteSpanGuard` closed | `116 / 116` | **`85 / 85` (`100.0%`)** | preserved |
| **3-hop certified quotes** | **`0`** | **`4` (`3 / 1 / 0`)** | **re-activated** |
| Recovery attempts started | 79 (`0 / 19 / 60`) | **`41` (`2 / 20 / 19`)** | **−48.1%** |
| Negative cache inserted / hits / saved | n/a | **`32 / 15 / 15`** | new |
| Negative cache expired (30s TTL) | n/a | **13** | clean TTL |
| **Fee refreshes completed & cache updated** | 46 | **`773` (`37 / 394 / 342`)** | **16.8×** |
| Fee cache hits (`A / B / C`) | `5 / 0 / 0` (5) | **`0 / 3 / 5` (8)** | +60.0% |
| Fee cache expired (`A / B / C`) | `0 / 3 / 34` (37) | **`1 / 0 / 3` (4)** | **−89.2%** |
| `sync_live_observed` (400ms probes) | `5 / 0 / 0` (5/15) | **`0 / 3 / 5` (8/15)** | **+60.0%** |
| `accounting` / `lifecycle` invariants | `true / true` | **`true / true`** | all 3 runs |
| Slot stall warnings / unclassified errors | `0 / 0` | **`0 / 0`** | clean |
| Gross+ / Net+ | `0 / 0` | **`0 / 0`** | none proven |
| Best gross (lamports) | `−119` (Run C) | `−2,934` (Run A) | no edge |

---

## 4. Per-Run Phase 17 Results

| Metric | `runA-curated` | `runB-targeted` | `runC-targeted` |
|---|---:|---:|---:|
| Elapsed / Exit | 461.5s / 0 | 224.7s / 0 | 209.9s / 0 |
| Monitored pools / Candidates | 140 / 65 | 9,258 / 150 | 9,258 / 146 |
| Harvested / Accepted / Stale | 17 / 11 / 6 | 61 / 35 / 26 | 73 / 39 / 34 |
| Exact quotes completed / snapshot rejected | 4 / 7 | 8 / 27 | 14 / 25 |
| `ExactQuoteSpanGuard` (cap/cert/start/comp) | `14 / 14 / 14 / 14` | `32 / 32 / 32 / 32` | `39 / 39 / 39 / 39` |
| **2-hop / 3-hop certified quotes** | **`11 / 3`** | **`31 / 1`** | **`39 / 0`** |
| Scheduler `enqueued` (`2-hop / 3-hop`) | `104 / 20` | `436 / 9` | `423 / 8` |
| Scheduler `consumed` (`2-hop / 3-hop`) | `20 / 4` | `60 / 1` | `73 / 0` |
| Scheduler `borrowed` (`2-hop / 3-hop`) | `15 / 3` | `60 / 0` | `73 / 0` |
| Recovery `detected / started / failed` | `2 / 2 / 2` | `21 / 20 / 20` | `22 / 19 / 19` |
| Negative cache `inserted / hits / saved / exp` | `2 / 0 / 0 / 1` | **`15 / 8 / 8 / 6`** | **`15 / 7 / 7 / 6`** |
| Fee pre-warm `completed / failed / cache_upd` | `37 / 277 / 37` | `394 / 46 / 394` | **`342 / 0 / 342`** |
| Fee cache `hits / misses / expired` | `0 / 15 / 1` | `3 / 33 / 0` | **`5 / 36 / 3`** |
| `sync_live_observed` (400ms) | `0 / 5` | **`3 / 5`** | **`5 / 5`** |
| `provider_cooldown_skips` | `1,015` (storm) | `195` | **`0`** |
| `capture_p50_us / cert_p50_us / eq_p50_us` | `209 / 7 / 88,379` | `105 / 4 / 10,220` | `147 / 6 / 14,931` |
| Gross+ / Net+ | `0 / 0` | `0 / 0` | `0 / 0` |

---

## 5. Candid Defect Found Live in `runA-curated`

`schedule_proactive_fee_refreshes` fired every `1,000ms` without checking whether the provider was currently in cooldown. During Run A's transient provider failure window, this produced **`fee_prewarm_failed = 277`**, **`provider_cooldown_skips = 1,015`**, and stretched runtime to `461.5s`. In contrast, when providers were healthy (`runC-targeted`), the exact same code achieved **`342 / 345 (99.1%)` completed, `0` failed, `0` cooldown skips, `5 / 5` `sync_live_observed`, and `fee_oracle_cache_expired: 34 → 3 (−91.2%)`**.

**Exact Phase 18 fix:** gate `schedule_proactive_fee_refreshes` with an active-cooldown check + exponential backoff (`3–5s`) so a transient provider error never causes a proactive refresh storm.

---

## 6. Quality Gates & Secret Scan

```text
cargo fmt --all -- --check                          exit 0  (PASS)
cargo test -p bot phase17_ --quiet                  4 passed, 0 failed (PASS)
cargo clippy --workspace --all-targets -- -D warnings  exit 0  (PASS)
cargo test --workspace --quiet                      1,567 passed, 0 failed, 2 ignored (PASS)
cargo build --release -p bot --bin scan_multi       exit 0  (PASS, 11,390,976 bytes)
Secret scan (artifacts/phase17-negative-cache-fee-refresh-3hop-20261231/)  SECRET_SCAN_HITS: []
```

---

## 7. Verification Status Matrix

| Capability | Status |
|---|---|
| Negative Account Quarantine (`30s` TTL, `10k` max, slot-aware invalidation) | **Implemented, Unit-tested, Mainnet shadow-tested (`15` saves, `−48.1%` recovery calls)** |
| Proactive Fee Oracle TTL Refresh (`5s` TTL, `1.5s` lead, FIFO cap `2`) | **Implemented, Unit-tested, Mainnet shadow-tested (`runC: 342/345, 0 fail, 5/5 sync_live`; cooldown-gate fix needed for `runA`)** |
| Fair 70/30 2-Hop / 3-Hop Budget & Funnel Telemetry | **Implemented, Mainnet shadow-tested (`4` certified 3-hop quotes, `3` in curated Run A)** |
| `max_slot_skew=0`, `ExactQuoteSpanGuard`, accounting/lifecycle invariants | **Verified across all 3 runs (`85/85`, `true/true`)** |
| Live profitability / tx build / simulation | **Not verified (`SCAN_SIMULATE=0`, `0` gross-positive routes)** |
| Genuine net-positive WSOL arbitrage opportunity | **NOT PROVEN** |

---

## 8. Recommended Next Phase (Phase 18)

1. **Add provider-cooldown gating + backoff** inside `schedule_proactive_fee_refreshes` (eliminating the Run A retry storm while preserving Run C's `99.1%` completion and `−91.2%` expiry drop).
2. **Pre-filter / extend negative-cache TTL** for repeatedly absent uninitialized PDAs and pass explicit `MissingAccountClass` (tick array / bin array) from the DEX adapter so quarantined accounts are grouped precisely by DEX and account type.
3. **Do NOT relax `max_slot_skew=0` or enable live submission** until a genuinely gross-positive, fee-complete, net-positive WSOL route is discovered.
