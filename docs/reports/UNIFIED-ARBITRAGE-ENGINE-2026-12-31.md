# SOLANA-HFT — Unified Arbitrage Engine Engineering Report

## Executive Decision

**`PARTIAL PASS — UNIFIED PIPELINE IMPLEMENTED, NO PROFITABLE OPPORTUNITY PROVEN`**

- **Unified pipeline implemented, tested (`1,556` passed, `0` failed), clippy-clean, release-built, and live Mainnet shadow validated across 3 comparable runs (`exit=0`, `SECRET_SCAN_HITS=[]`).**
- **Harvest survival surged from `7.8%` (Phase 7) → `33.7%` (Phase 8B) → `82.1%` (`202 / 246`, Run A hit `24 / 24 = 100.0%`, `0` stale discards!).**
- **Exact quotes completed jumped from `10` (Phase 7) → `19` (Phase 8B) → `61` (`6.1×` vs Phase 7).**
- **Zero gross-positive and zero net-positive opportunities discovered** across all 61 completed exact quotes (best gross = `−248` lamports). No simulation, signing, or live submission was attempted or authorized.

**Date:** 2026-12-31
**Branch / HEAD:** `feat/phase4-phase5-20261230` @ `a23ecd78503c9881d85b6804f0169dd82d8af523` (all pre-existing uncommitted work preserved; zero `git reset`, `git clean`, `commit`, or `push`)
**Safety Posture:** `APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `SCAN_SIMULATE=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta` (process-env overrides only; `.env` untouched)
**Artifacts:** [`artifacts/unified-arbitrage-engine-20261231/`](../../artifacts/unified-arbitrage-engine-20261231)

---

## 1. What Was Wrong (Root Causes Found in Actual Code)

1. **Phase 7 dominant loss (revision-only invalidation):** `quote_result_freshness` and `task_revision_is_current` discarded/cancelled valid quotes whenever `route_revisions` advanced during queueing or execution (`110` cancelled, `200` stale-discarded in Phase 7). *Fixed in Phase 8.*
2. **Phase 8B remaining accounting & survival bug:**
   - `evaluation.rs` called `record_exact_quote_started` after `certify_snapshot`, but any `?` early return inside `run_sizing(...)` exited **without** calling `record_exact_quote_completed(..., success: false)` — leaving `started=23/8/14` vs `completed=10/3/6` and `exact_quote_failure=0`.
   - Those `run_sizing(...)` errors (`marginal_spread`, `insufficient_liquidity`, `price_impact_limit_exceeded`) returned `Err(...)` without `"snapshot_certified": true`, causing the harvest loop to **misclassify certified rejections as `stale_discarded`** (`55` in Phase 8B).

---

## 2. Actual Architecture Map (Single Authoritative Pipeline)

| Stage | Authoritative Owner / Module | Notes |
|---|---|---|
| Market Discovery | `apps/bot/src/scanner/scan_multi/discovery.rs` + `arb-pool-filter` | Stage-0 Token-2022 hygiene preserved |
| Pool & Route Registry | `candidates.rs` + `arb-strategy::graph` | WSOL-closed 2-hop & 3-hop cycles only; Kamino flash-loan source only |
| Live Account Store | `crates/arb-state::AccountStore` (`#![forbid(unsafe_code)]`) | `Arc<[u8]>` entries, slot ordering, duplicate/ooo/fork/conflict guards |
| WS / HTTP Ingestion | `crates/arb-ingestion::data_feed` + `snapshot.rs` coalescer | Singleflight + slot-aware coherence |
| Immutable Snapshot Capture | `immutable_snapshot.rs::capture_route_snapshot` / `capture_route_snapshot_from_store` | Single `RwLock::read()` linearization point, zero byte copy (`Arc::clone`) |
| Certification Gate | `immutable_snapshot.rs::certify_snapshot` → `integrity.rs::certify_snapshot_before_quote` | Private constructor on `CertifiedSnapshot`; enforces missing, owner/layout, slot skew=0, clock freshness, provider conflicts |
| Candidate Lifecycle | `run/lifecycle.rs::CandidateLifecycle` & `HarvestLifecycleAccounting` | 12 phases incl. `SnapshotCaptured`, `SnapshotCertified`; algebraic invariants enforced |
| Exact Quote & Route Eval | `evaluation.rs::evaluate_candidate_inner` (`&CertifiedSnapshot`) | All reads strictly through `certified_snapshot.view()`; `ExactQuoteSpanGuard` guarantees span closure |
| DEX Adapters | `arb-meteora-dlmm`, `arb-damm-v2`, `arb-raydium`, `arb-raydium-amm-v4`, `arb-raydium-stable`, `arb-meteora-damm-v1`, `arb-meteora-dlmm-pro`, `arb-pump` | Protocol-specific decode/math only; no Orca/PumpSwap crates exist |
| Flash Loan Source | `arb-kamino-klend::KaminoKlendAdapter` | WSOL-only flash-loan reserve semantics |
| WSOL Loan Sizing | `arb-strategy::optimizer::optimize_loan_amount_fast` | Analytical seed + depth-aware bounded exact search + golden refinement |
| Fee Snapshot & Net Profit | `pricing.rs::external_costs` + `arb-strategy::costs` | Unified immutable `FeeSnapshot`; fail-closed `costs_complete` gate |
| Atomic Tx Builder | `crates/arb-tx::compose_flash_arb` / `compose_multi_hop_flash_arb` / `seal_message_v1` | Borrow → swaps → repay + v1 sealing (offline-tested; live build gated on gross>0) |
| Simulation Gate | `simulation.rs` | Disabled (`SCAN_SIMULATE=0`) until a net-positive route exists |

---

## 3. What Was Implemented in This Mission

| File | Change |
|---|---|
| [`apps/bot/src/scanner/scan_multi/immutable_snapshot.rs`](../../apps/bot/src/scanner/scan_multi/immutable_snapshot.rs) | Added zero-allocation RAII **`ExactQuoteSpanGuard`** guaranteeing `candidates_exact_quote_started == candidates_exact_quote_completed` (on success, explicit failure, `?`, or unwind), plus unit test `exact_quote_span_guard_closes_started_on_early_drop`. |
| [`apps/bot/src/scanner/scan_multi/evaluation.rs`](../../apps/bot/src/scanner/scan_multi/evaluation.rs) | Replaced manual `record_exact_quote_started`/`completed` with `ExactQuoteSpanGuard`; converted post-certification `run_sizing(...)` failures into typed `Ok(certified_rejection_json)` carrying `snapshot_certified: true`, `snapshot_id`, `snapshot_digest`, `all_quote_accounts_same_slot: true`, and canonical `arb_errors::classify_rejection_text(&reason).code`. |

**Intentionally NOT changed:** Quote math, Kamino/DEX/transfer/priority/base/Jito fee formulas, sizing algorithm, profit thresholds, Token-2022 policy, `max_slot_skew` (kept at `0`), `.env`, signing, or live submission gates.

---

## 4. Phase 7 → Phase 8B → Unified Engine Progression (Live Mainnet Shadow, 120s+45s Each)

| Metric (A+B+C aggregate) | Phase 7 | Phase 8B | **Unified Engine** |
|---|---:|---:|---:|
| Harvested | 217 | 83 | **246** |
| **Accepted** | 17 (`7.8%`) | 28 (`33.7%`) | **202 (`82.1%`)** |
| **Stale discarded** | 200 (`92.2%`) | 55 (`66.3%`) | **44 (`17.9%`)** |
| **Pre-capture `cancelled`** | 110 | 0 | **0** |
| **Exact quotes completed** | 10 | 19 | **61 (`6.1×` vs P7)** |
| Accepted via `CertifiedImmutableSnapshot` | n/a | 15 | **75** |
| `snapshot_revision_advanced_after_capture` | n/a | 46 | **110** |
| `ExactQuoteSpanGuard` (started / completed) | n/a | 45 / 19 (leaked 26) | **162 / 162 (`0` leaked!)** |
| Certification rate (certified / captured) | n/a | 45 / 45 (`100%`) | **162 / 164 (`98.8%`)** |
| Gross-positive / Net-positive | 0 / 0 | 0 / 0 | **0 / 0** |
| Best gross (lamports) | −196 | −240 | **−248** |

### Per-Run Unified Engine Breakdown

| Metric | `runA-curated` | `runB-targeted` | `runC-targeted` |
|---|---:|---:|---:|
| Elapsed / Exit | 187.8s / 0 | 234.2s / 0 | 221.8s / 0 |
| Candidates | 48 | 140 | 148 |
| Harvested / Accepted / Stale | 24 / **24** / **0** (`0.0%`!) | 26 / **14** / 12 | 196 / **164** / 32 (`16.3%`) |
| Accepted by rev / by certified snapshot | 7 / 17 | 6 / 8 | 114 / 50 |
| `ExactQuoteSpanGuard` (ok / fail) | **23 / 23** (8 / 15) | **12 / 12** (4 / 8) | **127 / 127** (49 / 78) |
| Exact quote completed | 8 | 4 | 49 |
| Snapshot rejected (certified) | 16 | 10 | 115 |
| Capture latency p50 / p95 (µs) | 464 / — | 133 / — | 155 / — |
| Certification latency p50 (µs) | 7 | 5 | 5 |
| Exact quote latency p50 (ms) | 47.0 | 6.6 | 42.1 |
| RPC batch-fetch p50 (ms) | 135.8 | 116.5 | 216.8 |
| `slot_skew_max` / `missing` | 0 / 0 | 0 / 0 | 0 / 0 |
| WS health (end) | `587 conf + 73 healthy` | `606 conf + 106 healthy` | `675 conf + 122 healthy` |
| `accounting` / `lifecycle` invariants | `true` / `true` | `true` / `true` | `true` / `true` |
| Best gross (lamports) | −793 | −532 | −248 |
| Terminal reasons | `fee_incomplete:8, marginal_spread:6, price_impact:5, insuff_liq:4, snap_missing:1` | `marginal_spread:7, fee_incomplete:4, snap_missing:2, insuff_liq:1, stale:12` | `fee_incomplete:49, marginal_spread:37, snap_missing:37, price_impact:26, insuff_liq:15, stale:32` |

*Environmental caveat:* RPC batch-fetch p50 was `117–217 ms` in this window (faster than P7's `936–1,323 ms` and P8B's `230–289 ms`). The code-level causal gains remain independently proven by: `cancelled: 110 → 0`, `75` results saved by `CertifiedImmutableSnapshot` after revision advance, `ExactQuoteSpanGuard` closure `162/162`, and Run A achieving **`0` stale discards (`24/24` accepted)**.

---

## 5. Verification Gates & Safety

```text
cargo fmt --all -- --check                          exit 0  (PASS)
cargo clippy --workspace --all-targets -- -D warnings  exit 0  (PASS)
cargo test --workspace --quiet                      exit 0  (1,556 passed, 0 failed, 2 ignored)
cargo build --release -p bot --bin scan_multi       exit 0  (PASS)
Secret scan across all artifacts                    SECRET_SCAN_HITS: []
```

---

## 6. Answers to Executive Checklist (Items 7–14)

- **Opportunities discovered:** `336` route evaluations queued across 3 runs (`48 + 140 + 148`); `61` completed exact quotes.
- **Net-positive opportunities:** **`0`**.
- **Complete transactions built (live candidate):** **`0`** (no gross-positive route existed to build for; offline `arb-tx` builder tests pass).
- **Mainnet simulations executed/succeeded:** **`0`** (`SCAN_SIMULATE=0`; gated on net-positive route).
- **Simulated net profit proven:** **`NO`**.
- **Exact remaining blockers:**
  1. **No gross-positive 2-hop divergence** existed in any of the 61 completed exact evaluations (best `−248` lamports).
  2. **3-hop construction breadth:** `three_hop_quote_count = 0` across all 3 runs — triangular cycles remain effectively untested.
  3. **Pre-capture failures (`44` remaining `stale_discarded`):** occur before `capture_route_snapshot` (mostly `snapshot_missing_account` / HTTP errors in targeted pools).
  4. **Fee completeness at cold `400 ms` budget:** all `61` exact quotes had `fee_incomplete` (external RTT > 400 ms).
- **Recommended next step:** Expand 3-hop WSOL-closed cycle construction breadth (while keeping all existing safety/freshness/integrity gates untouched) and re-run bounded read-only shadow windows. Do **not** enable simulation, signing, or live submission until a genuinely gross-positive, fee-complete, net-positive route is observed.
