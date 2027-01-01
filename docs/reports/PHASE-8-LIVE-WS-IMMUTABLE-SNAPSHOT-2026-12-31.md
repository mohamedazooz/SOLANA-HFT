# SOLANA-HFT — Phase 8 Report: Live WS Immutable Snapshot Evaluation & Stale-Discard Elimination

**Date:** 2026-12-31
**Branch / HEAD:** `feat/phase4-phase5-20261230` @ `a23ecd78503c9881d85b6804f0169dd82d8af523` (all Phase 5, Phase 6, Phase 7, and Account-Integrity uncommitted modifications preserved intact; zero `git reset`, `git clean`, `commit`, or `push`)
**Safety Posture:** `APP_MODE=shadow`, `SCAN_SIMULATE=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled` (no signing, no simulation, no transaction submission, no `.env` modifications)
**Artifacts:** [`artifacts/phase8-live-ws-immutable-snapshot-20261231/`](../../artifacts/phase8-live-ws-immutable-snapshot-20261231) (`fmt-check.log`, `clippy.log`, `workspace-test.log`, `release-build.log`)

---

## 1. Executive Summary

Phase 8 implemented the **immutable snapshot pipeline** inside `scan_multi`:

`Live WS Store -> Capture Immutable Snapshot -> Certify Snapshot -> Exact Quote`

The dominant cause of Phase 7's 80–95% stale-discard loss was **revision-based invalidation after dispatch/capture**: any WebSocket update arriving while a task waited in the channel queue or while a worker evaluated a coherent snapshot bumped `route_revisions[route_index]`, causing both premature pre-execution cancellation (`stale_revision_cancelled`) and harvest-time rejection (`stale_discarded`) even when the captured snapshot was coherent and valid.

**What changed (additive, minimal, zero `unsafe`):**
- Added [`apps/bot/src/scanner/scan_multi/immutable_snapshot.rs`](../../apps/bot/src/scanner/scan_multi/immutable_snapshot.rs) implementing `StaleDiscardReason` (11 explicit classifications), `CapturedAccount`, `ImmutableRouteSnapshot`, `CaptureContext`, `FreshnessPolicy`, `CertifiedSnapshot` (private constructor — only `certify_snapshot` can create one), `capture_route_snapshot`, `capture_route_snapshot_from_store`, `certify_snapshot`, and thread-safe `Phase8SnapshotMetrics`.
- Integrated `CertifiedSnapshot` into [`evaluation.rs`](../../apps/bot/src/scanner/scan_multi/evaluation.rs) so Exact Quote, static gates, marginal spread filter, and optimizer read strictly from `certified_snapshot.view()` (`&SnapshotView` backed by immutable `Arc<[u8]>`).
- Integrated `SnapshotCaptured` and `SnapshotCertified` phases into [`lifecycle.rs`](../../apps/bot/src/scanner/scan_multi/run/lifecycle.rs) and the harvest loop in [`run/entry.rs`](../../apps/bot/src/scanner/scan_multi/run/entry.rs).
- Updated [`run/quote_workers.rs`](../../apps/bot/src/scanner/scan_multi/run/quote_workers.rs) to stop cancelling queued tasks purely due to `shared_route_revisions` advancement before capture (recorded as an observation metric instead), and added `QuoteResultFreshness::CertifiedImmutableSnapshot` so certified coherent snapshots are **not** discarded merely because `route_revisions` advanced after capture.

**Honest scope disclosure:**
- **No profitability change or claim:** quote math, flash-loan sizing, fee formulas, Token-2022 gates, and profit thresholds were untouched. Zero positive opportunities were claimed.
- **No live shadow mainnet run was executed inside this session** (logs/metrics reported here are strictly from offline deterministic unit/concurrency tests and full workspace verification gates).

---

## 2. Phase 7 Baseline (from [`PHASE-7-PROFITABLE-OPPORTUNITY-DISCOVERY-2026-12-30.md`](PHASE-7-PROFITABLE-OPPORTUNITY-DISCOVERY-2026-12-30.md))

| Metric | Phase 7 Run A (curated) | Phase 7 Run B (targeted) | Phase 7 Run C (targeted) |
|---|---:|---:|---:|
| Candidates | 49 (49 2-hop / 0 3-hop) | 139 (138 2-hop / 1 3-hop) | 142 (140 2-hop / 2 3-hop) |
| Snapshot accepted / stale_discarded | 3 / 52 | 4 / 16 | 10 / 132 |
| Stale discard share | ~94.5% | ~80.0% | ~93.0% |
| Exact quotes completed | 3 | 3 | 4 |
| Gross-positive / Net-positive | 0 / 0 | 0 / 0 | 0 / 0 |
| Best gross (lamports) | −4,457 | −196 | −3,709 |

---

## 3. Exact Stale-Discard Root-Cause Table

| Stale rejection location | Current condition | Why it rejects | Required behavior (Phase 8) |
|---|---|---|---|
| `run/entry.rs:2715` + `run/quote_workers.rs:470` (`quote_result_freshness`) | `route_revisions[i] != result.revision` AND NOT (`same_slot && quote_slot > latest_update_slot`) | Any WS update arriving during evaluation bumps `route_revisions[i]`, discarding valid coherent quotes (`stale_discarded`). | Accept `CertifiedImmutableSnapshot` when `snapshot_certified == true && all_quote_accounts_same_slot == Some(true)`; record `snapshot_revision_advanced_after_capture` as an observation metric. |
| `run/quote_workers.rs:205` (`task_revision_is_current`) | `shared_route_revisions[i] != task.revision` | Cancelled queued tasks before execution with `stale_revision_cancelled` before they even captured live state. | Do not cancel queued tasks solely on revision advance; track observation metric and capture fresh immutable state inside worker. |
| `evaluation.rs:822-835` (`ensure_pool_unchanged`) | Pool bytes changed between `discovery_view` and `view` | Two-step snapshot fetch lets pool move mid-eval and invokes `certify_snapshot_before_quote(..., revision_consistent: false)`. | Capture one `ImmutableRouteSnapshot`, certify into `CertifiedSnapshot`, and consume strictly `certified_snapshot.view()`. |
| `integrity.rs:652` (`certify_snapshot_before_quote`) | Missing accounts, owner/layout invalid, slot skew > max, stale clock, unresolved same-slot provider conflict | Real integrity failures (must keep rejecting). | Kept 100% enforced and mapped to explicit `StaleDiscardReason` variants. |
| `snapshot.rs:2213` (`record_revision_mismatch`) | Coalescer detects digest mismatch across refetched accounts | Protects HTTP batch coalescing integrity. | Preserved untouched; distinct from post-capture WS revision advancement. |

---

## 4. Architecture Before & After

```text
Before:
  WS update -> bump route_revisions[i] -> worker pre-check cancels (stale_revision_cancelled)
                                       -> evaluation reads view -> harvest rejects (stale_discarded)

After (Phase 8):
  Live WS Store (AccountStore, Arc<[u8]> entries)
    -> Capture Immutable Snapshot (single RwLock::read() linearization point, zero-copy Arc clones)
    -> Certify Snapshot (freshness, slot skew, owner/layout, subscription health, provider conflict)
    -> CertifiedSnapshot (private constructor; type-level gate)
    -> Exact Quote (&SnapshotView from &CertifiedSnapshot; zero mutable store reads)
    -> Harvest accepts CertifiedImmutableSnapshot even if live route_revisions advanced
```

---

## 5. Files Changed

| File | Change |
|---|---|
| `apps/bot/src/scanner/scan_multi/immutable_snapshot.rs` (new) | Core Phase 8 pipeline: `StaleDiscardReason`, `CapturedAccount`, `ImmutableRouteSnapshot`, `CaptureContext`, `FreshnessPolicy`, `CertifiedSnapshot`, `capture_route_snapshot`, `capture_route_snapshot_from_store`, `certify_snapshot`, `Phase8SnapshotMetrics`, + 4 unit/concurrency tests |
| `apps/bot/src/scanner/scan_multi/mod.rs` | Registered `mod immutable_snapshot;` |
| `apps/bot/src/scanner/scan_multi/integrity.rs` | Removed `#[cfg(test)]` on `AccountIntegrityAuditor::account_status` so certification reads real per-account integrity status |
| `apps/bot/src/scanner/scan_multi/run/lifecycle.rs` | Added `CandidatePhase::SnapshotCaptured` and `CandidatePhase::SnapshotCertified` + `note_snapshot_captured` / `note_snapshot_certified` |
| `apps/bot/src/scanner/scan_multi/run/quote_workers.rs` | Stopped pre-capture revision cancellation; added `QuoteResultFreshness::CertifiedImmutableSnapshot` and `quote_result_freshness_with_certification` + unit test |
| `apps/bot/src/scanner/scan_multi/evaluation.rs` | Wired `capture_route_snapshot` → `certify_snapshot` → `certified_snapshot.view()` into Exact Quote & marginal-spread reject path; attached snapshot metadata & recorded Phase 8 metrics |
| `apps/bot/src/scanner/scan_multi/run/entry.rs` | Harvest accepts `CertifiedImmutableSnapshot`; tracks `quote_results_accepted_by_certified_snapshot`; updates `CandidateLifecycle` phases; emits `phase8_immutable_snapshot_metrics` in report JSON |

---

## 6. Snapshot Ownership, Linearization & Certification Rules

- **Ownership:** Zero `unsafe` code (`AccountStore` crate has `#![forbid(unsafe_code)]`). Each `CapturedAccount` holds an `Arc<[u8]>` cloned from `AccountSnapshot.data` — subsequent WS updates insert new `Arc<[u8]>` allocations into `AccountStore`'s `HashMap` without mutating captured bytes. No full-account byte copying.
- **Linearization point:** `AccountStore::bundle_live_with_static` acquires a single `RwLock::read()` on `AccountStore::snapshots`. No global lock is held during certification or Exact Quote.
- **Certification rules (`certify_snapshot`):**
  1. All required accounts present (`AccountMissing`).
  2. Snapshot age at capture/certification ≤ `FreshnessPolicy::max_age_at_capture_ms` (`SnapshotTooOld`; default `5_000` ms).
  3. Subscription health policy satisfied when `require_healthy_subscription` is set (`SubscriptionUnhealthy`).
  4. No `Unknown` integrity on required accounts when `require_known_integrity` is set (`AccountIntegrityUnknown`).
  5. `slot_skew <= policy.max_slot_skew` (`SlotIncoherent`; default `0`).
  6. Existing `certify_snapshot_before_quote` gate enforced for owner/layout (`AccountIntegrityInvalid`), clock staleness (`SnapshotTooOld`), and unresolved same-slot provider conflicts (`ProviderConflict`).
- **Freshness policy:** Separate budgets for `max_age_at_capture_ms` (`5_000`), `max_age_at_quote_start_ms` (`10_000`), `max_age_at_quote_end_ms` (`30_000`), `max_slot_skew` (`0`), and `max_staleness_slots` (from scanner config). Live mutable revision is **never** used to invalidate a certified snapshot.

---

## 7. Stale-Discard Classifications

Explicit independent counters emitted under `phase8_immutable_snapshot_metrics.rejections`:
`snapshot_too_old`, `slot_incoherent`, `account_missing`, `account_integrity_unknown`, `account_integrity_invalid`, `subscription_unhealthy`, `provider_conflict`, `snapshot_capture_race`, `candidate_queue_expired`, `quote_deadline_exceeded`, `snapshot_certification_failed`.

Observation metric (NOT a rejection): `snapshot_revision_advanced_after_capture`.

---

## 8. Test & Quality Gate Evidence

```text
cargo fmt --all -- --check                              PASS (exit 0)
cargo clippy --workspace --all-targets -- -D warnings   PASS (exit 0)
cargo test --workspace --quiet                          PASS — 1,555 passed, 0 failed, 2 ignored (72 test binaries)
cargo build --release -p bot --bin scan_multi           PASS — Finished `release` profile [optimized] target(s) in 3m 59s
```

New Phase 8 tests (all passed):
- `immutable_snapshot::tests::immutable_snapshot_bytes_survive_ws_updates_and_revision_advance` — verifies captured bytes and digest are untouched after live `AccountStore` updates and certification succeeds after revision advancement.
- `immutable_snapshot::tests::certify_rejects_expired_age_slot_skew_missing_unknown_owner_sub_and_conflict` — verifies every rejection reason (`AccountMissing`, `SlotIncoherent`, `AccountIntegrityInvalid`, `SnapshotTooOld`, `SubscriptionUnhealthy`, `AccountIntegrityUnknown`, `ProviderConflict`).
- `immutable_snapshot::tests::concurrent_ws_updates_never_mix_account_versions_in_snapshot` — multi-threaded writer thread mutating accounts A/B/Clock across 100 slots concurrently with 50 captures; proves zero mixed versions.
- `immutable_snapshot::tests::quote_deadline_exceeded_is_classified_explicitly` — verifies `QuoteDeadlineExceeded`.
- `quote_workers::tests::phase8_certified_immutable_snapshot_survives_live_revision_advance` — verifies uncertified stale revisions are still rejected, certified coherent snapshots survive revision advancement, and incoherent certified snapshots are still rejected.

Existing regression suites (`integrity::tests::*`, `lifecycle::tests::*`, `arb-state`, `arb-strategy`, DEX adapters): all green inside the 1,555-test workspace run.

---

## 9. Two-Hop / Three-Hop Coverage & Profitability

- Both two-hop and three-hop routes flow through the same `evaluate_candidate_inner` → `capture_route_snapshot` → `certify_snapshot` → `certified_snapshot.view()` path and increment `two_hop_quote_count` / `three_hop_quote_count` independently.
- Profitability logic was **not** modified. No live mainnet opportunity run was performed in this session, so gross/net positive counts from Phase 8 live runs are **NOT MEASURED** (do not assume positive profitability).

---

## 10. Safety Verification

- No `.env` edits performed.
- No private keys accessed; no signing, simulation, or transaction submission performed.
- Zero `git reset`, `git clean`, `commit`, or `push`. All pre-existing Phase 5–7 and Account-Integrity uncommitted changes preserved.

---

## 11. Go / No-Go & Next Step

- **Code & Offline Correctness Gate (Gate A & E): `PASS`.** Immutable snapshot pipeline, type-level certification gate, explicit stale-discard classifications, race-safety test, `fmt`, `clippy -D warnings`, and `1,555` workspace tests all pass.
- **Live Shadow Candidate-Survival Benchmark (Gate B, C, D): `PENDING`.** Next step is to run bounded read-only shadow windows (`APP_MODE=shadow`, `SCAN_SIMULATE=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, 120s+45s curated & targeted) using the compiled release binary to measure actual before/after candidate-to-Exact-Quote survival rate, `snapshot_revision_advanced_after_capture`, capture/certification latency distributions, and memory cost against Phase 7.
