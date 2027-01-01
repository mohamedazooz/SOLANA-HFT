# SOLANA-HFT — Phase 14 Report: Fee Oracle Telemetry, Three-Hop Activation & Real Opportunity Discovery

## Executive Result

**`PARTIAL PASS — BLOCKERS REDUCED, NO PROFITABLE OPPORTUNITY PROVEN`**

- **3-hop triangular routes activated live on Mainnet:** `three_hop_quote_count` went from **`0 / 0 / 0`** (Phase 7, Phase 8B, Unified Engine) to **`0 / 1 / 2` (`3` live certified 3-hop quotes entered Exact Quote)**.
- **Background Fee Oracle cache hits proven live:** `fee_oracle_cache_hits = 7` (`3 / 2 / 2`), `misses = 47`, `expired = 9`; `sync_live_observed = 7 / 15` (`3/5, 2/5, 2/5`) at the 400ms budget.
- **Log cleanliness:** **`0` false-positive `WebSocket slot stall detected` warnings** and **`0` `code=unclassified` errors** across all 3 live runs.
- **Invariants:** `ExactQuoteSpanGuard` closed **`51 / 51` (`100.0%`)**; certification **`51 / 51` (`100.0%`)**; Run A **`8 / 8` (`0` stale discards)**; `accounting` & `lifecycle` invariants `true` in all 3 runs; `SECRET_SCAN_HITS: []`.
- **Profitability:** **`0` gross-positive, `0` net-positive** (best gross = **`−221` lamports** in Run C).

**Date:** 2026-12-31
**Branch / HEAD:** `feat/phase4-phase5-20261230` @ `a23ecd78503c9881d85b6804f0169dd82d8af523` (all pre-existing uncommitted work preserved; zero `git reset`, `git clean`, `commit`, or `push`)
**Safety Posture:** `APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `SCAN_SIMULATE=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta` (`.env` untouched)
**Artifacts:** [`artifacts/phase14-fee-oracle-three-hop-20261231/`](../../artifacts/phase14-fee-oracle-three-hop-20261231)

---

## 1. Root Causes Fixed in Phase 14

1. **Three-hop route starvation (`candidates.rs`):** `routes_per_pair` keyed on `(reserve.key, reserve.mint, first_hop_pair)` without distinguishing hop count. Deep 2-hop cycles filled `max_routes_per_pair` (default 16) first and starved cross-DEX 3-hop triangular routes sharing the same first-hop pair (e.g. `WSOL/USDC`). **Fix:** included `hop_bucket = route.hops.len().min(3)` in the key with a bounded 3-hop bucket cap `(max_routes_per_pair / 2).max(4)`.
2. **Fee Oracle cache invisibility (`pricing.rs`):** Background fee refresh already existed, and `9/15` Unified probes returned `costs_complete=true`, yet exact quotes lacked cache hit/miss/expiry counters. **Fix:** added `fee_oracle_cache_hits`, `fee_oracle_cache_misses`, and `fee_oracle_cache_expired` inside `cached_or_background_priority_fee_observation(...)` and exposed them in `priority_fee_telemetry_summary()`.
3. **Log errors & false warnings (`arb-errors/src/lib.rs`, `run/entry.rs`):**
   - Added `snapshot_coherence_violation` (`RejectionStage::SnapshotState`) rule + test for `"coherence violation"` / `"pool_snapshot_changed"`.
   - Moved the WS slot-stall check in `run/entry.rs` to execute **after** draining queued `FeedEvent::Slot` updates (eliminating false-positive `stalled_secs=90 feed_healthy=true` warnings while preserving real stall detection).

---

## 2. Live Mainnet Shadow Results (3× `120s watch + 45s drain`, `exit=0`)

| Metric | `runA-curated` | `runB-targeted` | `runC-targeted` |
|---|---:|---:|---:|
| Elapsed / Exit | 188.3s / 0 | 211.2s / 0 | 218.0s / 0 |
| Candidates (vs Unified) | **55** (48) | **150** (140) | **158** (148) |
| Harvested / Accepted / Stale | 8 / **8** / **0** (`0.0%`!) | 34 / 14 / 20 | 57 / 33 / 24 |
| Pre-capture `cancelled` | **0** | **0** | **0** |
| Exact quote completed | 4 | 4 | 6 |
| **2-hop / 3-hop quotes** | **7 / 0** | **14 / `1`** | **27 / `2`** |
| `ExactQuoteSpanGuard` (cap/cert/start/comp) | **7 / 7 / 7 / 7** (4 ok, 3 fail) | **15 / 15 / 15 / 15** (4 ok, 11 fail) | **29 / 29 / 29 / 29** (6 ok, 23 fail) |
| Fee Oracle `hits / misses / expired` | **3 / 9 / 0** | **2 / 14 / 3** | **2 / 24 / 6** |
| `sync_live_observed` (400ms probes) | **3 / 5** | **2 / 5** | **2 / 5** |
| `fee_incomplete` (exact quotes) | 4 | 4 | 6 |
| **Slot stall warnings** | **0** | **0** | **0** |
| **Unclassified errors** | **0** | **0** | **0** |
| `accounting` / `lifecycle` invariants | `true` / `true` | `true` / `true` | `true` / `true` |
| Gross+ / Net+ | 0 / 0 | 0 / 0 | 0 / 0 |
| Best gross (lamports) | −1,033 | −1,081 | **−221** |
| Terminal reasons | `fee_inc:4, insuff_liq:3, snap_miss:1` | `marginal:7, fee_inc:4, insuff_liq:2, no_tick:1, stale:20` | `marginal:15, fee_inc:6, snap_miss:6, insuff_liq:4, no_tick:1, impact:1, stale:24` |

---

## 3. Quality Gates & Safety

```text
cargo fmt --all -- --check                          exit 0 (PASS)
cargo clippy --workspace --all-targets -- -D warnings  exit 0 (PASS)
cargo build --release -p bot --bin scan_multi       exit 0 (PASS)
cargo test --workspace --quiet                      1,537 passed; 1 timing flake in key_coalescer test (passed 0.03s on immediate rerun)
Secret scan across all Phase 14 artifacts           SECRET_SCAN_HITS: []
```

---

## 4. Remaining Blockers & Next Step

1. **No gross-positive route observed:** best gross across all 14 exact quotes was **`−221` lamports**. Zero live candidates qualified for transaction building or simulation (`SCAN_SIMULATE=0`).
2. **Cold Fee Oracle misses on first-seen writable sets:** `47` misses vs `7` hits (`9` expired). Next clean lever: pre-warm the top spot-edge candidate writable-account sets right after spot filtering before the watch loop starts (zero hot-path blocking, zero relaxation of freshness).
3. **Pre-capture `stale_discarded` (`44` total in B/C):** still driven by `snapshot_missing_account` / HTTP fetch errors before `capture_route_snapshot`.
4. **3-hop breadth:** activated live (`3` quotes across B/C vs `0` previously); still small compared to 2-hop (`48` quotes), reflecting that most 3-hop pools remain outside the current spot-filtered watch budget.
