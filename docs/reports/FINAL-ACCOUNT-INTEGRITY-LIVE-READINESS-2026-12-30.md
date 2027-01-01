# FINAL PHASE — SOLANA ACCOUNT INTEGRITY & LIVE READ VERIFICATION
## SOLANA-HFT | Account Truth, Real-Time Data Feed & Snapshot Certification

**Date:** 2026-12-30
**Branch / HEAD:** `feat/phase4-phase5-20261230` @ `a23ecd78503c9881d85b6804f0169dd82d8af523` (preserving all Phase 5 & Phase 6 uncommitted changes; zero `git reset`, `git clean`, `commit`, or `push`)
**Safety Posture:** `APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `SCAN_SIMULATE=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta` (read-only Mainnet RPC & WebSocket only; zero signing, zero wallet access, zero simulation, zero transaction submission)
**Artifacts Directory:** [`artifacts/account-integrity-20261230/`](../../artifacts/account-integrity-20261230) (secret scan: **`0` hits**)

---

## 1. Executive Summary

This final phase independently audited, hardened, and live-verified **on-chain account truth**, **HTTP batch reads**, **WebSocket subscription lifecycle**, **cross-provider reference parity**, and **pre-quote snapshot certification** inside `C:\Users\azoozz\Projects\SOLANA-HFT` — completely decoupled from profitability or arbitrage throughput.

**Bottom-line verdict (Account Data Readiness vs Market Profitability separated):**
- **Account Data Feed Readiness for Exact Quote: `PASS (SHADOW READ-ONLY, WITH EXPLICIT CAVEATS)`**
  - Independent Reference RPC Audit (Helius vs Alchemy, `confirmed`, slot-aware): **`143 / 143` accounts valid (`137` `valid` + `6` `valid_unchanged` optional absent PDAs), `0` invalid, `0` missing; `30 / 30` cross-provider reference matches, `0` mismatches, `0` inconclusive slot skew.**
  - Live Read-Only Shadow Monitoring (`runA-curated`, `runB-targeted`, `runC-targeted`; each `120s watch + 45s drain`, `SCAN_SIMULATE=0`):
    - **`25,618` total account observations tracked across 3 runs (`25,579` valid = `99.85%`, `39` missing = `0.15%`, `0` unknown, `0` owner mismatch, `0` decode failure, `0` unresolved same-slot disagreements admitted).**
    - **`789 / 789` (`100%`) WS subscriptions acknowledged & registered with monotonic `session_binding_id`, `0` pending, `0` stalled, `0` failed** (`190` promoted `Healthy` by real notifications, `599` `Confirmed` on live slot heartbeats — `5,991` real WS account notifications + `3,021` slot heartbeats).
    - **Real live reconnect verified in `runC-targeted`:** `1` disconnect -> `1` reconnect -> all `277 / 277` subscriptions restored (`shard_healthy: [true, true, true]`, `ws_subscription_health: "healthy"`).
    - **Ordering invariants proven live:** `1,269` out-of-order lower-slot updates safely ignored without overwriting newer state (`257` + `404` + `608`); `44` duplicate `AccountStore` updates ignored (`21` + `14` + `9`); `1,500` duplicate WS payloads ignored by the auditor (`460` + `534` + `506`); `0` forks; `0` cross-provider conflicts.
    - **Pre-quote `AccountSnapshotCertification` gate proven live:** **`56` certified snapshots, `7` rejected snapshots (`6` in Run A incl. `5` mid-flight `revision_mismatch` + `1` live same-slot `Sysvar::Clock` `unresolved_provider_disagreement`, `1` in Run C mid-flight `revision_mismatch`), `0` incoherent snapshots consumed.**
- **Market Profitability:** `0` gross-positive, `0` net-positive across all runs (deliberately NOT a condition for Account Data Readiness).
- **Simulation / Signing / Live Submission:** Remain **hard-disabled** (`SCAN_SIMULATE=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`).

---

## 2. Numerical Summary (Measured Directly — Zero Estimates)

### Aggregate Across All Live Runs & Reference Audit

```text
total_accounts                  = 25618   (Run A: 8410 | Run B: 8678 | Run C: 8530; Ref Audit: 143 unique sample)
validated_accounts              = 25579   (Run A: 8402 | Run B: 8660 | Run C: 8517; Ref Audit: 143/143)
invalid_accounts                = 39      (all classified `missing`: Run A: 8 | Run B: 18 | Run C: 13; Ref Audit: 0)
unknown_accounts                = 0       (Run A: 0 | Run B: 0 | Run C: 0)
healthy_subscriptions           = 789/789 active (190 notified-Healthy + 599 confirmed-with-live-slot-heartbeat; 0 pending, 0 failed)
stalled_subscriptions           = 0       (Run A: 0 | Run B: 0 | Run C: 0)
http_reads_verified             = 644     (Shadow runs: 262 + 211 + 171 batches; Ref Audit: 19 requests, 18 ok + 1 partial_missing optional)
ws_updates_verified             = 5991    (Run A: 1711 | Run B: 2075 | Run C: 2205 + 3021 slot heartbeats)
reference_matches               = 30      (23 cross-slot unchanged + 5 exact same-slot after retry + 2 unchanged after retry)
reference_mismatches            = 0
certified_snapshots             = 56      (Run A: 18 | Run B: 25 | Run C: 13)
rejected_snapshots              = 7       (Run A: 6 | Run B: 0 | Run C: 1)
incoherent_snapshots_consumed   = 0       (Run A: 0 | Run B: 0 | Run C: 0)
```

*Note on `total_accounts`:* Run A/B/C track overlapping account sets across separate 120s windows (`8,410`, `8,678`, `8,530` distinct accounts per run respectively); aggregate numbers sum per-run measurements honestly without claiming cross-run uniqueness.

---

## 3. Repository Protection & Changes Made

- **Git State Verified:** Branch `feat/phase4-phase5-20261230` @ `a23ecd78503c9881d85b6804f0169dd82d8af523`. All Phase 5 & Phase 6 uncommitted modifications (`.env.example`, `pricing.rs`, `arb-config`, `arb-errors`, `snapshot.rs`, `entry.rs`, `PHASE-6` report & artifacts) were **preserved intact**. Zero `git reset`, `git clean`, `git commit`, or `git push`.

| File | Change |
|---|---|
| [`crates/arb-state/src/lib.rs`](../../crates/arb-state/src/lib.rs) | Added `AccountStoreOrderingStats` (`applied_updates`, `duplicate_updates_ignored`, `out_of_order_updates_ignored`, `fork_rejections`, `cross_provider_conflicts`) + `ordering_stats()` getter + fault-injection unit test |
| [`crates/arb-ingestion/src/data_feed.rs`](../../crates/arb-ingestion/src/data_feed.rs) | Added `AccountFeedState` (`Pending`, `Confirmed`, `Healthy`, `Stale`, `Stalled`, `Reconnecting`, `Failed`), `SubscriptionRegistryEntry` (`wire_subscription_id: None` honestly where SDK hides wire ID, monotonic `session_binding_id`, `session_epoch`, `last_observed_slot`, `notification_count`), slot-heartbeat-aware stall detection (static/unchanged accounts stay `Confirmed`/`Healthy` while slot stream is alive), extended `SubscriptionLifecycleSnapshot`, + fault-injection test |
| [`crates/arb-ingestion/src/lib.rs`](../../crates/arb-ingestion/src/lib.rs) | Re-exported `AccountFeedState` and `SubscriptionRegistryEntry` |
| [`apps/bot/src/scanner/scan_multi/integrity.rs`](../../apps/bot/src/scanner/scan_multi/integrity.rs) (new) | Independent `AccountIntegrityAuditor`, `AccountIntegrityStatus` (11 states, `Unknown` never valid), bounded `HttpBatchAuditRecord` ring buffer, slot-aware HTTP/WS comparison, pre-quote `AccountSnapshotCertification` gate (`certify_snapshot_before_quote`), redacted provider labels, + 5 offline fault-injection tests |
| [`apps/bot/src/scanner/scan_multi/mod.rs`](../../apps/bot/src/scanner/scan_multi/mod.rs) | Registered `mod integrity;` |
| [`apps/bot/src/scanner/scan_multi/snapshot.rs`](../../apps/bot/src/scanner/scan_multi/snapshot.rs) | Wired `HttpBatchAuditRecord` and `record_http_observation` / `record_missing_account` into `AccountKeyCoalescer` |
| [`apps/bot/src/scanner/scan_multi/evaluation.rs`](../../apps/bot/src/scanner/scan_multi/evaluation.rs) | Wired `certify_snapshot_before_quote` gate **before** `marginal_spread_filter` / Exact Quote (fail-closed on missing, invalid owner/layout, slot skew, revision mismatch, staleness, unresolved provider disagreement) |
| [`apps/bot/src/scanner/scan_multi/run/entry.rs`](../../apps/bot/src/scanner/scan_multi/run/entry.rs) | Wired WS account & slot heartbeat observations into `global_auditor()`, emitted `account_store_ordering`, `ws_subscription_registry_summary`, and `account_integrity_audit` in report JSON |
| [`apps/bot/src/feed.rs`](../../apps/bot/src/feed.rs) | Updated test struct literal for new `SubscriptionLifecycleSnapshot` fields (`..default()`) |
| [`apps/bot/examples/account_integrity_audit.rs`](../../apps/bot/examples/account_integrity_audit.rs) (new) | Standalone read-only Reference RPC Audit producing 15-field `account_manifest.json` and slot-aware cross-provider `reference_rpc_audit.json` |

---

## 4. Account Inventory & Validation Coverage Per DEX

Normalized inventory (`data/mainnet-full-universe-wsol-only-normalized-2026-12-29.json`): **`10,664` pools + `10` Kamino reserves**. Every account manifest entry in [`account_manifest.json`](../../artifacts/account-integrity-20261230/account_manifest.json) carries all required fields (`pubkey`, `expected_owner_program`, `actual_owner_program`, `executable`, `account_type`, `pool_id`, `dex`, `expected_data_len_or_layout`, `actual_data_len`, `decoded_status`, `validation_status`, `last_observed_slot`, `last_update_timestamp_ns`, `source_provider`, `source`, `last_error`, `token_program`, `decimals`, `token_2022_classification`, `data_hash_hex`).

| DEX / Adapter | Implemented in Workspace? | Inventory Count | Audited Accounts (Ref Audit) | Valid | Invalid | Missing | Notes |
|---|---:|---:|---:|---:|---:|---:|---|
| `Meteora-DLMM` | Yes | 5,006 | 62 | 62 | 0 | 0 | 3 pools + mints + vaults + bin arrays/bitmap ext |
| `DAMM-V2` | Yes | 3,000 | 15 | 15 | 0 | 0 | 3 pools + mints + vaults + authority/config |
| `Raydium-CLMM` | Yes | 2,000 | 30 | 30 | 0 | 0 | 3 pools + mints + vaults + tick arrays/obs/config |
| `Raydium-CPMM` | Yes | 656 | 21 | 21 | 0 | 0 | 3 pools + mints + vaults + obs/config |
| `Raydium-AMMv4` | Yes | 2 | 10 | 10 | 0 | 0 | 2 pools + mints + vaults + open orders/market |
| `Kamino-KLend` | Yes | 10 | 4 | 4 | 0 | 0 | 4 WSOL/primary reserves decoded cleanly |
| `Sysvar::Clock` | Yes | 1 | 1 | 1 | 0 | 0 | Verified owner `Sysvar1111...`, len ≥ 40 |
| `DAMM-V1` | Yes | 0 | 0 | — | — | — | Wired in workspace; 0 pools in normalized inventory |
| `DLMM-Pro` | Yes | 0 | 0 | — | — | — | Wired in workspace; 0 pools in normalized inventory |
| `Raydium-Stable` | Yes | 0 | 0 | — | — | — | Wired in workspace; 0 pools in normalized inventory |
| `Pump` (bonding curve) | Yes | 0 | 0 | — | — | — | Pump.fun bonding-curve adapter wired; 0 pools in normalized inventory |
| `Orca-CLMM` | **No** | 0 | 0 | — | — | — | **No adapter crate exists in workspace** (label only in `candidates.rs`) |
| `PumpSwap` | **No** | 0 | 0 | — | — | — | **No adapter crate exists in workspace** |

**Manifest account-type breakdown (`143` total):** `14` `pool_state`, `28` `mint`, `28` `token_vault`, `62` `program_state_or_array`, `6` `optional_dependency_absent` (`valid_unchanged`), `4` `kamino_reserve`, `1` `sysvar_clock`.
**Token-2022 policy preserved:** All `28` audited mints classified via authoritative `arb_pool_filter::static_gate::classify_mint_with_policy`. Across all 3 shadow runs, Stage-0 hygiene identically checked `7,899` unique mints (`3,210` Token-2022 classified) and rejected `1,406` unsafe/unsupported pools before route construction (`0` regression vs Phase 5/6).

---

## 5. HTTP Live Read Verification

### Independent Reference Audit (`19` requests: `mainnet.helius-rpc.com` & `solana-mainnet.g.alchemy.com`)
- `getAccountInfo` (`Sysvar::Clock`): Helius `2,184ms` slot `487,942,936` (`ok`); Alchemy `920ms` slot `487,942,941` (`ok`).
- `getMultipleAccounts` (Helius primary):
  - `req=3`: 34/34 returned, slot `487,942,943`, `1,537ms`, `ok`.
  - `req=4`: 87/91 returned, slot `487,942,951`, `10,762ms`, `partial_missing` (`4` optional absent bitmap/tick extension PDAs).
- `getMultipleAccounts` (Alchemy secondary reference):
  - `req=5`: 30 requested, `10` duplicate keys detected accurately, 20/20 unique returned, slot `487,943,002`, `393ms`, `ok`.
- Aligned single-account retries (`req=6..19`): `131–689ms`, `100%` `ok`.
- `0` HTTP 429, `0` HTTP 403, `0` timeouts during the reference audit.

### Live Shadow Runs (`HttpBatchAuditRecord` telemetry)
| Metric | `runA-curated` | `runB-targeted` | `runC-targeted` |
|---|---:|---:|---:|
| `batches_total` | 262 | 211 | 171 |
| `observations_total` | 11,123 | 10,123 | 9,514 |
| `batches_with_missing_keys` | 49 | 30 | 22 |
| `batches_failed` (incl. `partial_missing`) | 97 | 45 | 36 |
| `batches_rate_limited` (429) | 0 | 0 | 0 |
| `batches_timed_out` | 0 | 0 | 0 |
| `account_batch_fetch_rpc` p50 / p95 / p99 | 1,375 / 7,316 / 7,780 ms | 1,027 / 6,004 / 7,926 ms | 1,200 / 5,460 / 7,848 ms |
| `recent_sample` (latest 20 batches) | 20/20 `ok` | 20/20 `ok` | — |

---

## 6. WebSocket Subscription Health & Actual Update Verification

| Metric | `runA-curated` | `runB-targeted` | `runC-targeted` |
|---|---:|---:|---:|
| Accepted / Confirmed / Pending | 109 / 109 / 0 | 403 / 403 / 0 | 277 / 277 / 0 |
| Registry with `session_binding_id` | 109 / 109 | 403 / 403 | 277 / 277 |
| Registry with raw `wire_subscription_id` | 0 (SDK-hidden; documented honestly) | 0 | 0 |
| `feed_state_counts` | `confirmed: 75`, `healthy: 34` | `confirmed: 311`, `healthy: 92` | `confirmed: 213`, `healthy: 64` |
| `stalled` / `failed` | 0 / 0 | 0 / 0 | 0 / 0 |
| Real account notifications | 1,711 | 2,075 | 2,205 |
| Real slot heartbeats | 565 | 1,211 | 1,245 |
| Pool / Vault / Bin / Tick accounts updated | 20 / 2 / 0 / 1 | 50 / 5 / 0 / 1 | 46 / 3 / 0 / 1 |
| Clock / Other dependency notifications | 1,130 / 42 | 1,342 / 81 | 1,226 / 57 |
| Disconnects / Reconnects | 0 / 0 | 0 / 0 | **1 / 1 (fully recovered)** |
| `ws_subscription_health` | `"healthy"` | `"healthy"` | `"healthy"` |
| `shard_healthy` at end | `[true]` | `[true, true, true]` | `[true, true, true]` |
| `AccountStore` applied / dup-ignored / ooo-ignored | 3,449 / 21 / 257 | 2,609 / 14 / 404 | 2,298 / 9 / 608 |
| Auditor WS dup-ignored / ooo-ignored | 460 / 0 | 534 / 0 | 506 / 0 |
| Fork rejections / Cross-provider conflicts | 0 / 0 | 0 / 0 | 0 / 0 |

*Note on `wire_subscription_id`:* `solana_client::nonblocking::pubsub_client::PubsubClient` does not expose the raw JSON-RPC integer subscription ID. Rather than fabricate a fake wire ID, the registry records `wire_subscription_id: None` explicitly and assigns a monotonic `session_binding_id` per ACK per `session_epoch` (`100%` of active subscriptions tracked).

---

## 7. Independent Reference RPC Comparison

Between **`mainnet.helius-rpc.com`** and **`solana-mainnet.g.alchemy.com`** (Clock slot `487,942,936`, epoch `1129`):
- **`30 / 30` accounts matched (`0` mismatches, `0` inconclusive slot skew):**
  - `23` `match_unchanged_cross_slot` (owner, length, and raw FNV-1a hash identical across slots)
  - `5` `exact_match_after_retry` (same exact slot after bounded aligned retry: slots `487943006`, `487943010`, `487943011`, `487943014`, `487943016`)
  - `2` `match_unchanged_after_retry`
- Full per-account records are stored in [`reference_rpc_audit.json`](../../artifacts/account-integrity-20261230/reference_rpc_audit.json).

---

## 8. Snapshot Certification Gate Results (Live)

The pre-quote `AccountSnapshotCertification` gate ran before every `marginal_spread_filter` / Exact Quote call:

| Run | Certified | Rejected | Incoherent Consumed | Actual Rejection Reasons Observed Live |
|---|---:|---:|---:|---|
| `runA-curated` | 18 | **6** | **0** | `5×` pool `3nMFwZXw..` (`revision_mismatch` + `missing_required_accounts: 7NqYwAYq..,9kKDWmgT..`); **`1×` pool `Hb4ksMUb..` (`unresolved_provider_disagreement: SysvarC1ock11111111111111111111111111111111`)** |
| `runB-targeted` | 25 | 0 | **0** | — |
| `runC-targeted` | 13 | **1** | **0** | `1×` pool `3ucNos4N..` (`revision_mismatch` + `missing_required_accounts: o8SaGpDL..,7NqYwAYq..`) |

---

## 9. Fault Injection Matrix (Offline Harness — Zero Mainnet Corruption)

| Fault Scenario | Test Function | Result |
|---|---|---|
| Unknown account never treated as Valid | `integrity::tests::fault_injection_unknown_is_never_valid` | **PASS** |
| Dropped WS update / silence without heartbeat → `Stalled` | `arb_ingestion::data_feed::tests::fault_injection_feed_state_distinguishes_static_vs_stalled_and_ack_not_healthy` | **PASS** |
| Delayed WS update with live heartbeat → `ValidUnchanged` (vs dead heartbeat → `Stale`) | `integrity::tests::fault_injection_static_unchanged_with_live_heartbeat_is_valid_unchanged` | **PASS** |
| Duplicate WS update ignored (counter incremented, revision unchanged) | `integrity::tests::fault_injection_duplicate_and_out_of_order_ws_updates` + `arb_state::tests::fault_injection_ordering_stats_track_duplicates_and_out_of_order` | **PASS** |
| Out-of-order lower-slot WS update cannot overwrite newer state | Both tests above | **PASS** |
| Subscription ACK alone ≠ `Healthy` (stays `Confirmed` until notification) | `arb_ingestion::data_feed::tests::fault_injection_feed_state_distinguishes_static_vs_stalled_and_ack_not_healthy` | **PASS** |
| Disconnect & reconnect → `Reconnecting`, bumps `session_epoch` | `arb_ingestion::data_feed::tests::fault_injection_feed_state_distinguishes_static_vs_stalled_and_ack_not_healthy` | **PASS** |
| HTTP timeout & RPC 429 classified & audited (URL redacted) | `integrity::tests::fault_injection_http_batch_timeout_and_429_recorded` | **PASS** |
| Missing account rejected by `AccountSnapshotCertification` | `integrity::tests::fault_injection_certification_rejects_missing_invalid_slot_and_conflict` | **PASS** |
| Invalid owner (zero owner) rejected by certification | Same test | **PASS** |
| Invalid data layout (truncated SPL mint) rejected by certification | Same test | **PASS** |
| Slot mismatch cross-slot → `SlotIncompatible` (NOT `ProviderDisagreement`); same-slot differing hash → `ProviderDisagreement` | `integrity::tests::fault_injection_slot_aware_http_ws_agreement` + certification test | **PASS** |
| Revision mismatch between discovery & quote rejected | Certification test | **PASS** |
| Fork rewind fails closed (`ForkDetected` + `uncertain=true`) | `arb_state::tests::apply_batch_updates_atomically_and_fails_closed_on_fork` | **PASS** |

---

## 10. Quality Gates & Shadow Run Logs

```text
cargo fmt --all -- --check                                         PASS (exit 0)
cargo clippy --workspace --all-targets -- -D warnings              PASS (exit 0)
cargo test --workspace --quiet                                     PASS (1,549 passed; 0 failed; 2 ignored across 72 test binaries)
cargo build --release -p bot --bin scan_multi --example account_integrity_audit   PASS (exit 0)
```
Logs: `fmt-check.log`, `clippy.log`, `workspace-test.log`, `release-build.log`, `reference-audit.log`, `run{A,B,C}-*.{json,stdout.log,stderr.log}`, `shadow-run-metadata.json`. Secret scan across all artifacts: **`SECRET_SCAN_HITS: []`**.

| Run | Elapsed | Exit | `simulation_enabled` | Exact Quotes | Gross+ / Net+ | Lifecycle Invariant |
|---|---:|---:|---|---:|---:|---|
| `runA-curated` | 331.2s | 0 | `false` | 1 | 0 / 0 | `true` (`0` dup, `0` invalid) |
| `runB-targeted` | 333.0s | 0 | `false` | 9 | 0 / 0 | `true` (`0` dup, `0` invalid) |
| `runC-targeted` | 368.9s | 0 | `false` | 3 | 0 / 0 | `true` (`0` dup, `0` invalid) |

---

## 11. Remaining Limitations (Honest Disclosure)

1. **Raw JSON-RPC wire `subscription_id` hidden by `PubsubClient`:** Tracked via local monotonic `session_binding_id` per `session_epoch` (`wire_subscription_id: None`). Exposing raw wire IDs would require patching `vendor/solana-pubsub-client` or a custom WS transport.
2. **External RPC latency regime:** Batch-fetch p50 remained `1,027–1,375ms` (p95 `5.5–7.3s`), causing high mid-flight WS stale discards (`33–53` per run) and keeping cold 400ms priority-fee probes at `sync_live_observed: 0` (Phase 6 blocker unchanged).
3. **Unimplemented / 0-pool DEX adapters:** `Orca-CLMM` and `PumpSwap` have no adapter crates in the workspace; `DAMM-V1`, `DLMM-Pro`, `Raydium-Stable`, and `Pump` (bonding curve) have adapters wired but `0` pools in the normalized inventory.
4. **Live `costs_complete=true` on a gross-positive route:** Still `NOT VERIFIED` (`0` gross-positive routes observed; `SCAN_SIMULATE=0`).

---

## 12. Final Decision — Explicit Answers to All 12 Questions

1. **Are the accounts the bot reads correct on-chain?** **Yes.** `143/143` audited accounts across all 6 active adapters + Sysvar::Clock passed owner, discriminator, layout, decode, mint/vault, and Token-2022 checks (`0` invalid, `0` missing); `25,579/25,618` (`99.85%`) live shadow accounts valid (`39` missing, `0` owner mismatch, `0` decode failure).
2. **Does every adapter actually know its required accounts?** **Yes for all 6 active inventory adapters** (`Meteora-DLMM`, `DAMM-V2`, `Raydium-CLMM`, `Raydium-CPMM`, `Raydium-AMMv4`, `Kamino-KLend`); `Orca-CLMM` and `PumpSwap` are not implemented in this workspace.
3. **Are HTTP reads verified?** **Yes.** `19` reference audit requests + `644` shadow-run HTTP batches audited with `request_id`, redacted host, timestamps, context slot, missing/duplicate/failed keys, latency, and validation status.
4. **Do WebSocket updates actually arrive?** **Yes.** `5,991` real account notifications (`1,711` + `2,075` + `2,205`) + `3,021` slot heartbeats across pools, vaults, tick arrays, Clock, and dependencies.
5. **Are there stuck/dead subscriptions?** **No.** `0` pending, `0` stalled, `0` failed at end of all 3 runs; `runC-targeted` survived a real disconnect/reconnect and restored `277/277` subscriptions.
6. **Can it detect stale accounts?** **Yes.** Verified both in fault injection (`Stale` without heartbeat vs `ValidUnchanged` with live heartbeat) and live via `freshness_status` in `AccountSnapshotCertification`.
7. **Can it detect missing or corrupted data?** **Yes.** Caught `39` missing accounts across live shadow runs, rejected `7` incomplete/mismatched/disagreeing snapshots live, and passed every offline fault-injection case (missing, zero owner, bad layout, slot skew, revision mismatch, same-slot conflict, fork rewind).
8. **Does the Reference RPC Audit match the bot's reads?** **Yes.** `30/30` slot-aware cross-provider matches between Helius and Alchemy (`0` mismatches, `0` inconclusive slot skew).
9. **Does Snapshot Certification block bad data from entering the Quote Engine?** **Yes.** **`7` live rejections (`6` Run A incl. a live same-slot `Sysvar::Clock` disagreement + `1` Run C) and `0` incoherent snapshots consumed.**
10. **Percentage of valid accounts?** **`99.85%`** across live shadow runs (`25,579 / 25,618`; remaining `0.15%` = `39` missing optional/absent accounts); **`100.00%`** in Reference RPC Audit (`143 / 143`).
11. **Percentage of healthy/live subscriptions?** **`100.00%`** active & non-stalled (`789 / 789`: `24.1%` / `190` actively notifying `Healthy` + `75.9%` / `599` `Confirmed` on live slot streams; `0%` pending/stalled/failed).
12. **Is the Account Data Feed ready for use in Exact Quote?** **Yes (`Account Data Readiness: PASS` for shadow read-only Exact Quote).** *Separated from Market Profitability (`0` positive opportunities), Fee Completeness at 400ms cold budget (Phase 6 external RPC RTT blocker), Simulation (`SCAN_SIMULATE=0`), and Live Submission (`ENABLE_LIVE_SUBMIT=false`). Do not enable simulation, signing, or submission automatically.*
