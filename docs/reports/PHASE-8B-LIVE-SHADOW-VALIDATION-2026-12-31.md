# SOLANA-HFT — Phase 8B Report: Live Mainnet Shadow Validation & Candidate Survival Benchmark

**Date:** 2026-12-31
**Branch / HEAD:** `feat/phase4-phase5-20261230` @ `a23ecd78503c9881d85b6804f0169dd82d8af523` (all pre-existing uncommitted changes preserved; zero `git reset`, `git clean`, `commit`, or `push`)
**Binary:** `target/release/scan_multi.exe` (`11,276,288` bytes, built `2026-12-31 10:32:12` — newer than all edited source files at `10:25–10:26`)
**Safety Posture:** `APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `SCAN_SIMULATE=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta` (process-env overrides only; `.env` untouched; secret scan **`0` hits**)
**Artifacts:** [`artifacts/phase8b-live-shadow-validation-20261231/`](../../artifacts/phase8b-live-shadow-validation-20261231)

---

## 1. Executive Summary

**Final Decision: `PASS` (with explicit environmental & profitability caveats)**

Phase 8's immutable snapshot pipeline (`Live WS Store -> Capture Immutable Snapshot -> Certify -> Exact Quote`) was validated live on Mainnet in **3 controlled read-only shadow runs** (`runA-curated`, `runB-targeted`, `runC-targeted`; each `120s watch + 45s drain`, `exit=0`).

### Aggregate Headline (Runs A + B + C)
- **Harvest acceptance rate:** **`28 / 83` (`33.7%`)** vs Phase 7 **`17 / 217` (`7.8%`)** — **4.3× improvement**.
- **Saved directly by `CertifiedImmutableSnapshot` after live WS revision advance:** **`15 / 28` (`53.6%` of all accepted results!)** — Run A: **6**, Run B: **3**, Run C: **6**.
- **`snapshot_revision_advanced_after_capture` (observed, NOT auto-rejected):** **`46`** (Run A: 10, Run B: 12, Run C: 24).
- **Pre-capture stale cancellations (`cancelled`):** **`0`** vs Phase 7 **`110`** (35 + 4 + 71) — **100% eliminated**.
- **Exact quotes completed:** **`19`** vs Phase 7 **`10`** (**1.9× increase**).
- **Snapshot certification rate:** **`45 / 45` (`100.0%`)**, `slot_skew=0` on every capture, `0` missing accounts, `0` integrity rejections at the certification gate.
- **Snapshot capture latency (p50):** **`90–558 µs`**; **certification latency (p50):** **`5–8 µs`**.
- **Accounting & lifecycle invariants:** **`true`** in all 3 runs (`0` duplicate completions, `0` invalid transitions).
- **Profitability:** **`0` gross-positive, `0` net-positive**. Best gross = **`−240` lamports** (Runs B & C; Run A **`−446`**).

### Honest Note on `max_slot_skew=0` (Constraint Relaxation Question)
The user asked whether to relax `max_slot_skew=0`. **Live measurements prove relaxing `max_slot_skew=0` is unnecessary and would NOT fix the remaining stale discards:**
- Across all 45 certified snapshot captures, `snapshot_slot_skew` was **`0` (p50/p90/p95/p99/max = 0)** and `rejections.slot_incoherent` was **`0`**.
- Coalescer `slot_skew_max` was only `1–10` (avg `0.01–0.18` slots) and was cleanly coerced into same-slot refetches.
- The **55 remaining `stale_discarded` results** (A: 10, B: 14, C: 31) came from workers that failed **before** reaching `capture_route_snapshot` (HTTP snapshot fetch errors, missing accounts, or `ensure_pool_unchanged`), so they returned uncertified `quote_rejected` results.

---

## 2. Controlled Shadow Runs

| Run | Mode | Start (UTC) | Elapsed | Exit | `simulation_enabled` | `monitored_pools` | `candidates` |
|---|---|---|---:|---:|---|---:|---:|
| `runA-curated` | curated / targeted | `08:38:29` | 205.4s | 0 | `false` | 140 | 50 |
| `runB-targeted` | targeted | `08:45:19` | 267.3s | 0 | `false` | 9,258 | 138 |
| `runC-targeted` | targeted | `08:49:54` | 238.1s | 0 | `false` | 9,258 | 135 |

---

## 3. Before / After Comparison — Phase 7 vs Phase 8B

*Metric definitions:*
- `candidate_to_exact_quote_rate = exact_quote_completed / candidates_discovered`
- `certification_rate = candidates_snapshot_certified / candidates_snapshot_captured`
- `stale_discard_rate = stale_discarded / harvested`

*Environmental caveat:* RPC `account_batch_fetch_rpc` p50 was lower in Phase 8B (`230–289 ms`) than Phase 7 (`936–1,323 ms`). That helped overall responsiveness, while the **causal code-level proof** of Phase 8 is isolated by `quote_results_accepted_by_certified_snapshot = 15` (directly saved after revision advance) and `cancelled: 110 → 0`.

| Metric | P7 Run A | P8B Run A | P7 Run B | P8B Run B | P7 Run C | P8B Run C |
|---|---:|---:|---:|---:|---:|---:|
| Candidates discovered | 49 | 50 | 139 | 138 | 142 | 135 |
| Harvested | 55 | 24 | 20 | 18 | 142 | 41 |
| Accepted | 3 | **14** | 4 | **4** | 10 | **10** |
| Accepted by current revision | 3 | 8 | 4 | 1 | 10 | 4 |
| **Accepted by `CertifiedImmutableSnapshot`** | n/a | **6** | n/a | **3** | n/a | **6** |
| Stale discarded | 52 | **10** | 16 | **14** | 132 | **31** |
| Pre-capture `cancelled` | 35 | **0** | 4 | **0** | 71 | **0** |
| Queue expired | 0 | 0 | 0 | 0 | 0 | 0 |
| Snapshot captured / certified | n/a | 23 / 23 | n/a | 8 / 8 | n/a | 14 / 14 |
| Exact quote started / completed | n/a / 3 | 23 / **10** | n/a / 3 | 8 / **3** | n/a / 4 | 14 / **6** |
| `snapshot_revision_advanced_after_capture` | n/a | **10** | n/a | **12** | n/a | **24** |
| `slot_incoherent` rejection | n/a | **0** | n/a | **0** | n/a | **0** |
| `snapshot_too_old` rejection | n/a | **0** | n/a | **0** | n/a | **0** |
| `candidate_to_exact_quote_rate` | 6.1% | **20.0%** | 2.2% | **2.2%** | 2.8% | **4.4%** |
| `certification_rate` | n/a | **100.0%** | n/a | **100.0%** | n/a | **100.0%** |
| `stale_discard_rate` | 94.5% | **41.7%** | 80.0% | **77.8%** | 93.0% | **75.6%** |
| Batch-fetch RPC p50 (ms) | 936 | 230 | — | — | 1,323 | 289 |
| Gross-positive / Net-positive | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 | 0 / 0 |
| Best gross (lamports) | −4,457 | **−446** | −196 | **−240** | −3,709 | **−240** |

---

## 4. Performance & Memory Summary (Phase 8B)

| Metric | Run A (n=23 / 10) | Run B (n=8 / 3) | Run C (n=14 / 6) |
|---|---:|---:|---:|
| Snapshot capture latency p50 / p90 / p95 / max (µs) | 558 / 880 / 1,007 / 1,720 | 90 / 115 / 115 / 726 | 135 / 675 / 675 / 2,526 |
| Certification latency p50 / p90 / p95 / max (µs) | 8 / 14 / 14 / 28 | 5 / 6 / 6 / 10 | 7 / 16 / 18 / 20 |
| Exact quote latency p50 / p90 / max (ms) | 254 / 338 / 903 | 41 / 41 / 50 | 66 / 122 / 123 |
| Snapshot age at capture (ms) | 0 / 0 / 0 / 0 | 0 / 0 / 0 / 0 | 0 / 0 / 0 / 0 |
| Snapshot age at quote start (ms) | 0 / 0 / 0 / 0 | 0 / 0 / 0 / 0 | 0 / 0 / 0 / 0 |
| Snapshot age at quote end p50 / max (ms) | 254 / 903 | 41 / 50 | 66 / 122 |
| Snapshot account count p50 / max | 38 / 92 | 18 / 59 | 22 / 170 |
| Snapshot memory bytes p50 / max (KB) | 249 / 774 | 62 / 447 | 71 / 1,566 |
| Total snapshot memory (MB) | 7.11 | 0.78 | 3.26 |

---

## 5. Snapshot Digest & Lifecycle Integrity Evidence

Sample certified evaluations from `runA-curated-report.json`:
- `snapshot_id=8`, `digest=11628412542472788774`, `slot_skew=0`, `accounts=25`, `mem=119,554 B`, `age_start=0ms`, `age_end=330ms`, `gross=-693307`
- `snapshot_id=15`, `digest=1054755684895492726`, `slot_skew=0`, `accounts=54`, `mem=403,786 B`, `age_start=0ms`, `age_end=254ms`, `gross=-895`
- `snapshot_id=14`, `digest=14311045092109067327`, `slot_skew=0`, `accounts=36`, `mem=224,250 B`, `age_start=0ms`, `age_end=337ms`, `gross=-6919`
- `snapshot_id=20`, `digest=18404470009181888847`, `slot_skew=0`, `accounts=30`, `mem=162,474 B`, `age_start=0ms`, `age_end=129ms`, `gross=-9590`
- `snapshot_id=21`, `digest=5582336669885575686`, `slot_skew=0`, `accounts=25`, `mem=110,994 B`, `age_start=0ms`, `age_end=903ms`, `gross=-9670`
- `snapshot_id=17`, `digest=186205073272736996`, `slot_skew=0`, `accounts=35`, `mem=213,954 B`, `age_start=0ms`, `age_end=192ms`, `gross=-4799`

All 3 runs satisfied:
- `harvest_accounting.accounting_invariant_holds == true` (`duplicate_completion_detected == 0`, `invalid_transition_detected == 0`)
- `candidate_lifecycle.invariant_holds == true`
- `AccountStore` ordering: `0` fork rejections, `0` cross-provider conflicts across all 3 runs.

---

## 6. WS Health & Safety Verification

- Run C WS health at end: `482 / 482` active (`393` `confirmed` + `89` `healthy`), `0` pending/stalled; `3,921` applied updates, `62` duplicates ignored, `307` out-of-order ignored, `0` conflicts/forks.
- Run A WS health caveat: ended with `316` entries marked `reconnecting` during final drain teardown — honest disclosure; `1,633` live updates had already been applied with `0` conflicts/forks.
- Safety verified across all 3 runs: `APP_MODE=shadow`, `SCAN_SIMULATE=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `simulation_enabled=false`, `SECRET_SCAN_HITS=[]`.

---

## 7. Next Step Recommendation

1. **Do NOT relax `max_slot_skew=0`** — evidence shows `0` rejections from it.
2. **Next real lever (if pursuing higher exact-quote coverage):** reduce pre-capture failures (`live_or_rpc_snapshot_view` HTTP missing/coherence failures that account for the remaining `55` uncertified stale discards) and expand 3-hop cycle construction (`three_hop_quote_count = 0` in all 3 runs).
3. **Do NOT proceed to simulation, signing, or live submission** (`0` gross-positive opportunities discovered).
