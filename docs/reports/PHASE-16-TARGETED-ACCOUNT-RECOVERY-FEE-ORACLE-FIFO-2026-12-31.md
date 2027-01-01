# SOLANA-HFT — Phase 16 Report: Targeted Missing Account Recovery, Fee Oracle FIFO Scheduling & Profitable Opportunity Rediscovery

## 1. Executive Verdict

**`NO PROFITABLE OPPORTUNITY PROVEN`** *(Fee Oracle FIFO Scheduler: **100% PASS**; Targeted Account Recovery: **diagnostic root-cause proof complete**; Profitability: **NOT REACHED**, closest ever at **`−119` lamports** in Run C.)*

- **Fee Oracle FIFO Scheduler (`46 / 46 = 100.0%`):** Kept `MAX_CONCURRENT_PRIORITY_FEE_FETCHES = 2` unchanged and queued excess requests in a bounded FIFO queue. **`46 / 46`** pre-warm requests completed and updated the cache (`0` failed, `0` queue-full, `0` expired, `0` cancelled, `0` cooldown-deferred) vs Phase 15's **`6 / 44 (13.6%)`**. `background_not_started` dropped **−54.0%** (`63 → 29`), and Run A hit **`5 / 5 (100%)` `sync_live_observed`** and **`5 / 12 (41.7%)` cache hits**.
- **Targeted Missing-Account Recovery proved the TRUE root cause of `snapshot_missing_account`:** Out of **`88`** missing accounts detected (`79` targeted recovery attempts launched with `max_slot_skew=0` preserved), **`0`** recovered, **`64 / 79 (81.0%)`** returned **`missing_after_recovery`** (still absent on a brand-new coherent RPC fetch), and **`15 / 79 (19.0%)`** hit **`recovery_ws_superseded`**. These are **genuinely non-existent / uninitialized on-chain accounts** (e.g. uninitialized CLMM tick arrays or DLMM bin arrays such as `y7na7a1hrTXEcm1Bi4RUwt8L4vmJUpGDBcdcdz2asEK`), not transient fetch drops.
- **Survival & throughput improved across the board:** Harvested **`121 → 205 (+69.4%)`**, accepted **`85 (70.2%) → 164 (80.0%, +9.8 pp)`**, stale rate **`29.8% → 20.0% (−9.8 pp)`**, exact quotes completed **`30 → 46 (+53.3%)`**, `ExactQuoteSpanGuard` **`116 / 116 (100.0%)`**.
- **Closest profitability observation:** **`best_gross = −119` lamports** (Run C; **`0` gross-positive, `0` net-positive**). No simulation or live transaction build was performed (`SCAN_SIMULATE=0`).

**Date:** 2026-12-31
**Branch / HEAD:** `feat/phase4-phase5-20261230` @ `a23ecd78503c9881d85b6804f0169dd82d8af523` (all pre-existing uncommitted work preserved; zero `git reset`, `git clean`, `commit`, or `push`)
**Safety Posture:** `APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `SCAN_SIMULATE=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta` (`.env` untouched)
**Binary:** `target/release/scan_multi.exe` (`11,354,112` bytes)
**Artifacts:** [`artifacts/phase16-targeted-recovery-fee-fifo-20261231/`](../../artifacts/phase16-targeted-recovery-fee-fifo-20261231)

---

## 2. Initial Git State & Modified Files

All pre-existing dirty-tree changes from prior phases were preserved intact.

**Phase 16 files added/modified:**
- **New:** [`apps/bot/src/scanner/scan_multi/recovery.rs`](../../apps/bot/src/scanner/scan_multi/recovery.rs) — `MissingAccountClass` (10 typed variants), `classify_recovery_failure()`, `is_transient_recovery_error()`, `RecoveryTelemetry` (all 18 counters + bounded latency ring p50/p95 + `by_reason` / `by_class`), `try_acquire_recovery_permit()` (bounded concurrency `2`, pubkey deduplication), `run_bounded_recovery()` (max 1 transient retry, permanent fail-fast), and 3 unit tests.
- [`apps/bot/src/scanner/scan_multi/mod.rs`](../../apps/bot/src/scanner/scan_multi/mod.rs) — registered `mod recovery;`.
- [`apps/bot/src/scanner/scan_multi/evaluation.rs`](../../apps/bot/src/scanner/scan_multi/evaluation.rs) — wired targeted recovery at the missing-account gate before `capture_route_snapshot` using a fresh coherent `fetch_snapshot_view` (never mutating any captured immutable snapshot, strictly preserving `max_slot_skew = 0`), recording `recovery_snapshot_recaptured` / `recovery_snapshot_certified` / `recovery_candidate_rescued` only after certification passes.
- [`apps/bot/src/scanner/scan_multi/pricing.rs`](../../apps/bot/src/scanner/scan_multi/pricing.rs) — implemented `FeePrewarmQueueState` bounded FIFO scheduler (`default=32, hard_cap=128`, exact writable-set dedup, `max_queue_age=10s`, shutdown cancellation) drained by at most `MAX_CONCURRENT_PRIORITY_FEE_FETCHES = 2` workers with zero locks held during network I/O, full Phase 16 lifecycle & latency telemetry, and unit test `phase16_fee_prewarm_fifo_order_dedup_capacity_expiry_and_cancel`.
- [`apps/bot/src/scanner/scan_multi/run/entry.rs`](../../apps/bot/src/scanner/scan_multi/run/entry.rs) — exposed `"targeted_account_recovery"` in report JSON.

---

## 3. Phase 15 vs Phase 16 Comparison (3× `120s watch + 45s drain`, `exit=0`)

| Metric (A+B+C aggregate) | Phase 15 | **Phase 16** | Delta |
|---|---:|---:|---:|
| Candidates (`A / B / C`) | `48 / 142 / 140` (330) | `47 / 141 / 140` (328) | −0.6% (comparable) |
| Harvested | 121 | **205** | **+69.4%** |
| Accepted | 85 (`70.2%`) | **164 (`80.0%`)** | **+9.8 pp** |
| Stale discarded | 36 (`29.8%`) | **41 (`20.0%`)** | **−9.8 pp** |
| Pre-capture `cancelled` | 0 | **0** | unchanged |
| **Exact quotes completed** | 30 (`9/11/10`) | **46 (`3/8/35`)** | **+53.3%** |
| `ExactQuoteSpanGuard` closed | `74 / 74` | **`116 / 116`** | **100.0%** |
| 2-hop / 3-hop certified quotes | `74 / 0` | `116 / 0` | see §7 |
| **Fee pre-warm `queued / completed / failed`** | `44 / 6 / 0` (`13.6%`) | **`46 / 46 / 0` (`100.0%`)** | **7.7×** |
| `fee_prewarm_cache_updated` | n/a | **`46 / 46` (`100.0%`)** | new |
| `background_not_started` | 63 | **29** | **−54.0%** |
| `sync_live_observed` (400ms probes) | `1 / 15` | **`5 / 15`** (Run A **`5/5`**) | **5.0×** |
| `fee_oracle_cache_hits` | 1 | **5** | **5.0×** |
| `missing_accounts_detected` (recovery) | n/a | **88** | new |
| `recovery_started / completed / failed` | n/a | **`79 / 0 / 79`** | **100% diagnosed** |
| `missing_after_recovery` | n/a | **`64 / 79` (`81.0%`)** | **root cause** |
| `recovery_ws_superseded` | n/a | **`15 / 79` (`19.0%`)** | safe race guard |
| `accounting` / `lifecycle` invariants | `true / true` | **`true / true`** | all 3 runs |
| Slot stall warnings / unclassified errors | `0 / 0` | **`0 / 0`** | clean |
| Gross-positive / Net-positive | `0 / 0` | **`0 / 0`** | none proven |
| Best gross (lamports) | `−1,276` (Run A) | **`−119` (Run C)** | closest ever |

---

## 4. Per-Run Phase 16 Results

| Metric | `runA-curated` | `runB-targeted` | `runC-targeted` |
|---|---:|---:|---:|
| Elapsed / Exit | 186.2s / 0 | 209.6s / 0 | 210.8s / 0 |
| Monitored pools / Candidates | 140 / 47 | 9,258 / 141 | 9,258 / 140 |
| Harvested / Accepted / Stale | 8 / **7** (`87.5%`) / 1 | 46 / **29** (`63.0%`) / 17 | 151 / **128** (`84.8%`) / 23 |
| Exact quote completed / snapshot rejected | 3 / 4 | 8 / 21 | **35** / 93 |
| `ExactQuoteSpanGuard` (cap/cert/start/comp) | `7 / 7 / 7 / 7` | `25 / 25 / 25 / 25` | `84 / 84 / 84 / 84` |
| `stale_discard_reasons` | `stale_or_incoherent_state: 1` | `snapshot_missing_account: 17` | `snapshot_missing_account: 23` |
| `fee_incomplete_reasons` | `priority_fee_cache_miss: 3` | `priority_fee_cache_miss: 8` | `priority_fee_cache_miss: 24`, `expired: 11` |
| Pre-warm `created / queued / started / ok / cache_upd / fail` | **`14/14/14/14/14/0`** | **`16/16/16/16/16/0`** | **`16/16/16/16/16/0`** |
| Pre-warm queue wait p50 / p95 (ms) | `1,132 / 2,177` | `831 / 2,097` | `1,099 / 2,579` |
| Pre-warm provider latency p50 / p95 (ms) | `368 / 453` | `269 / 426` | `331 / 700` |
| `background_not_started` | **`0`** | `6` | `23` |
| `fee_oracle_cache_hits / misses / expired` | **`5 / 7 / 0`** | `0 / 27 / 3` | `0 / 55 / 34` |
| `sync_live_observed / sync_attempts` | **`5 / 5`** | `0 / 5` | `0 / 5` |
| `missing_accounts_detected` | 0 | 21 | 67 |
| `recovery_started / completed / failed` | `0 / 0 / 0` | `19 / 0 / 19` | `60 / 0 / 60` |
| `missing_after_recovery` / `ws_superseded` | `0 / 0` | `15 / 4` | `49 / 11` |
| `recovery_queue_full / deduplicated` | `0 / 0` | `1 / 1` | `7 / 0` |
| Recovery latency p50 / p95 (ms) | n/a | `95.3 / 599.9` | `204.8 / 821.2` |
| `capture_p50_us / cert_p50_us / eq_p50_us` | `1,501 / 11 / 179,844` | `163 / 6 / 30,762` | `142 / 6 / 14,845` |
| `total_provider_requests / coalescer_batches` | 171 / 168 | 238 / 235 | 558 / 555 |
| Best gross (lamports) | `−2,281` | `−236` | **`−119`** |
| Gross+ / Net+ | `0 / 0` | `0 / 0` | `0 / 0` |

---

## 5. Fee Oracle FIFO Architecture & Telemetry (Workstream B)

- **Concurrency ceiling preserved:** `MAX_CONCURRENT_PRIORITY_FEE_FETCHES = 2`.
- **Bounded FIFO queue:** `SCAN_FEE_PREWARM_QUEUE_CAP` (default `32`, hard cap `128`), exact writable-account-set deduplication, `10s` max queue age expiry, graceful shutdown cancellation, zero locks held during network I/O.
- **Live result:** **`46 / 46 (100.0%)`** pre-warm jobs completed and updated cache (`0` failed, `0` queue-full, `0` expired, `0` cancelled, `0` cooldown-deferred). Queue depth at report time was **`0`** in all 3 runs (zero leaked/pending work).
- **Remaining gap:** After initial pre-warm completes, the `5,000ms` cache TTL causes repeated exact quotes during a 120s run to hit `fee_oracle_cache_expired` (`34` in Run C) or cold `misses` on non-prewarmed routes (`55` in Run C).

---

## 6. Targeted Recovery Architecture & Root Cause Proof (Workstream A)

- **Non-mutating invariant preserved:** Recovery never mutates an existing `CertifiedSnapshot` and preserves `max_slot_skew = 0`.
- **Live result:** **`79`** targeted recovery fetches executed (`19` Run B + `60` Run C) with p50 latency `95–205 ms`.
  - **`64 / 79 (81.0%)`** returned **`missing_after_recovery`**: a fresh coherent RPC refetch confirmed the account is genuinely absent on-chain (uninitialized tick/bin array PDA or closed account).
  - **`15 / 79 (19.0%)`** returned **`recovery_ws_superseded`**: live WS state changed during the recovery window.
  - **`0 / 79`** were transient provider timeouts, 429s, owner mismatches, or layout errors.
- **Implication:** Retrying these non-existent accounts on every dirty tick wastes ~100–200 ms per attempt and drives `40 / 41 (97.6%)` of remaining stale discards. The right engineering fix is a **bounded negative cache (missing-account quarantine TTL)** at route evaluation / dispatch time.

---

## 7. Route Coverage, Profitability, Transaction Qualification & Simulation (Workstreams D, E)

- **2-hop / 3-hop:** All `116` certified quotes in Phase 16 were 2-hop (`0` three-hop). Existing independent `hop_bucket` cap from Phase 14 remains intact; absence of 3-hop quotes reflects window-specific spot-filter ranking and budget competition.
- **Profitability:** **`0` gross-positive, `0` net-positive** across all `46` completed exact quotes. Best gross was **`−119` lamports** (Run C — closest to breakeven ever observed across Phases 4–16).
- **Transaction Qualification & Simulation:** Not triggered (`0` qualified candidates; `SCAN_SIMULATE=0`). No unprofitable candidate was forced through tx build or simulation.

---

## 8. Quality Gates & Secret Scan

```text
cargo fmt --all -- --check                          exit 0  (PASS)
cargo test -p bot phase16_ --quiet                  4 passed, 0 failed (PASS)
cargo clippy --workspace --all-targets -- -D warnings  exit 0  (PASS)
cargo test --workspace --quiet                      1,563 passed, 0 failed, 2 ignored (PASS)
cargo build --release -p bot --bin scan_multi       exit 0  (PASS, 11,354,112 bytes)
Secret scan (artifacts/phase16-targeted-recovery-fee-fifo-20261231/)  SECRET_SCAN_HITS: []
```

---

## 9. Verification Status Matrix

| Capability | Status |
|---|---|
| Fee Oracle bounded FIFO scheduler (`MAX_CONCURRENT=2`) | **Implemented, Unit-tested, Mainnet shadow-tested (46/46 = 100%)** |
| Targeted missing-account recovery gate & typed telemetry | **Implemented, Unit-tested, Mainnet shadow-tested (79/79 diagnosed)** |
| Exact `missing_after_recovery` root cause proof (`64/79`) | **Mainnet shadow-proven** |
| Non-mutating snapshot / `max_slot_skew=0` preservation | **Unit-tested & Mainnet shadow-verified** |
| Negative-cache quarantine for absent accounts | **Not implemented yet (recommended next action)** |
| Atomic Kamino tx build / read-only simulation of profitable route | **Not verified (0 qualified candidates)** |
| Genuine net-positive WSOL arbitrage opportunity | **NOT PROVEN** |

---

## 10. Single Clear Next Engineering Action

Add a **bounded negative-cache quarantine (TTL ~30–60s)** for pubkeys proven **`missing_after_recovery`** (stopping routes referencing uninitialized/non-existent accounts from wasting 79 recovery fetches and 40 stale discards per 3-run window), **plus** route-level **background Fee Oracle TTL refresh** (re-enqueuing expiring warm entries through the Phase 16 FIFO scheduler before they expire). Keep `max_slot_skew=0`, `SCAN_SIMULATE=0`, and all safety gates untouched.
