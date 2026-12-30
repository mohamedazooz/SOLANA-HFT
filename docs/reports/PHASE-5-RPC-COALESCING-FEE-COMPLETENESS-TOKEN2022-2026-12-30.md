# SOLANA-HFT — Phase 5 Report: RPC Coalescing, Fee Completeness & Token-2022 Safety Hygiene

**Date:** 2026-12-30
**Branch:** `feat/phase2-phase3-shadow-readiness` (`6a60b67`, PR `#144` against `main`)
**Mode & Cluster:** Shadow-only (`APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta`, `SCAN_SIMULATE=0`, `4` fixed workers, WSOL-only Kamino flash loans)
**Artifacts Directory:** [`artifacts/phase5-20261230/`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase5-20261230)

---

## 1. Executive Summary

Phase 5 implemented unified Stage-0 Token-2022 extension hygiene, structured priority-fee status and bounded sync completeness gating (`<=400ms`), `0ms`-eager key-level RPC coalescing (without Clock temporal caching), and separated candidate lifecycle / harvest accounting, validated against workspace quality gates and three bounded 120s-watch + 45s-drain mainnet shadow runs (`runA-curated`, `runB-targeted`, `runC-targeted`).

**Key Outcomes (Observed):**
- **Token-2022 Stage-0 Enforcement (`PASS`):** Unified [`classify_mint_with_policy`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-pool-filter/src/static_gate.rs) in [`arb-pool-filter`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-pool-filter/src/static_gate.rs) replaced ad-hoc byte parsing in [`discovery.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/discovery.rs) and [`curated.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/curated.rs). Across `7,899` unique mints (`3,210` Token-2022 extension-classified), Stage-0 rejected **`1,406`** unsupported/unsafe pools **before** route construction and scheduler admission (`Raydium-CLMM`: `1,007`, `Meteora-DLMM`: `274`, `DAMM-V2`: `63`, `Raydium-CPMM`: `62`). All **`11` `WSOL/PUMP`** pools (`program_id=0, authority!=0`), **`7` `ANT/USDC`**, and **`5` `NVDAx/SOL`** pools stopped cleanly at `unsupported_pool_configuration` (`hygiene_mint_rejected`), reaching `routes_constructed = 0` and never entering workers (removing `20` monitored pools in `curated` vs Phase 4: `160 -> 140`).
- **Key-Level RPC Coalescing (`PASS` on key sharing / `PARTIAL` on net latency due to external RPC slot churn):** [`AccountKeyCoalescer`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/snapshot.rs) recorded **`733`** coalescing hits across `58` partial overlaps in Run A (`334` batches / `337` total provider requests vs `432` in Phase 4), **`257`** hits / `56` overlaps in Run B (`275` batches / `278` requests vs `315` in Phase 4), and **`132`** hits / `30` overlaps in Run C (`200` batches / `203` requests). `clock_temporal_cache_enabled` remained strictly **`false`** across all runs. However, severe mainnet RPC network latency during the Phase 5 test window (`678–1,125ms` p50 vs `122–158ms` in Phase 4) triggered `663` coherent `context_slot_mismatch_count` re-fetches in Run A (`43` in Run B, `86` in Run C), preventing throughput (`exact_quotes_per_min`) or stale-discard rate (`57%–83%` of harvested) from beating Phase 4.
- **Priority Fee Completeness & Fail-Closed Guard (`PASS` on fail-closed integrity / `FAIL` on live `costs_complete=true` attainment):** Background refreshers collected `12/25` (Run A), `15/33` (Run B), and `4/16` (Run C) live observations (`helius-priority-fee-api-veryHigh` and `rpc-route-writable-fresh`), and Run B properly converted cached samples (`72,257` lamports, `100,000` budget-capped) while marking stale ones `stale_observation` (`costs_complete=false`). Both evaluated routes (`0` `gross_positive`) and all `5` cold probes in `SCAN_FEE_DIAGNOSTIC_PROBE=1` returned **`costs_complete=false`** (`priority_fee_status="provider_unavailable"`, sources `configured-cap-rpc-unavailable-cooldown` / `configured-cap-rpc-concurrency-saturated` under `MAX_CONCURRENT_PRIORITY_FEE_FETCHES=2` and `400ms` sync timeout against `>678ms` RPC RTT), proving fallbacks never falsify `costs_complete=true` and leaving live `costs_complete=true` unachieved under high-latency conditions. `jito_tip_status="not_applicable"` (`jito_tip_applicable=false`) held across 100% of snapshots.
- **Lifecycle & Harvest Accounting (`PASS`):** [`HarvestLifecycleAccounting`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/run/lifecycle.rs) tracked every candidate separately from worker start through harvest and terminal outcome with **`duplicate_completion_detected=0`**, **`invalid_transition_detected=0`**, and **`accounting_invariant_holds=true`** across all three runs.
- **Profitability (Zero Manufactured Opportunities):** Across all 3 comparable runs (`120s` watch + `45s` drain, `SCAN_SIMULATE=0`), **`0` gross-positive** and **`0` net-positive** routes occurred; all completed exact evaluations were `UNPROFITABLE_GROSS` (`-367` to `-701,354` lamports).

---

## 2. Initial Git State

- **Active Repository:** `C:\Users\azoozz\Projects\SOLANA-HFT`
- **Branch & HEAD:** `feat/phase2-phase3-shadow-readiness` (`6a60b67`, PR `#144` against `main`).
- **Git Safety Compliance:** Zero `git commit`, `git push`, `git reset`, `git clean`, force checkouts, or `.gitignore` changes executed.
- **Changed Workspace Files (`git status --short`):**
  - Modified tracked files: `.env.example`, `crates/arb-config/src/lib.rs`, `crates/arb-errors/src/lib.rs`, `crates/arb-pool-filter/src/lib.rs`, `crates/arb-pool-filter/src/static_gate.rs`, `crates/arb-tx/src/lib.rs`, and `apps/bot/src/scanner/scan_multi/{curated.rs,discovery.rs,evaluation.rs,mod.rs,pricing.rs,snapshot.rs,spot_filter.rs,run/entry.rs,run/lifecycle.rs,run/quote_workers.rs,run/scheduler.rs}`.
  - Untracked artifact/report directories preserved: `artifacts/phase4-20261230/`, `artifacts/phase5-20261230/`, `docs/reports/PHASE-4-MARKET-COVERAGE-FRESH-QUOTE-2026-12-30.md`, and `docs/reports/PHASE-5-RPC-COALESCING-FEE-COMPLETENESS-TOKEN2022-2026-12-30.md`.

---

## 3. Protected User Changes

All pre-existing Phase 1–4 working-tree changes, including [`docs/reports/METEORA-INVENT-DEEP-AUDIT.md`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/docs/reports/METEORA-INVENT-DEEP-AUDIT.md), updated curated inventory inside `data/`, and all Phase 4 implementations across [`arb-errors`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-errors/src/lib.rs), [`arb-tx`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-tx/src/lib.rs), [`spot_filter.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/spot_filter.rs), [`curated.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/curated.rs), and [`scheduler.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/run/scheduler.rs), were preserved intact without modification or reversion.

---

## 4. Root Cause Analysis

Phase 5 resolved four structural root causes identified in Phase 4:

1. **Stage-0 vs Final Gate Token-2022 Divergence (`WSOL/PUMP`, `ANT/USDC`, `NVDAx/SOL`):**
   - *Root Cause:* [`discovery.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/discovery.rs) previously used a hand-rolled TLV scanner that allowed `TransferHook` mints whenever `program_id == 0` even with `authority != 0`, and diverged from [`arb-pool-filter`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-pool-filter/src/static_gate.rs) and DEX adapter checks. As a result, `11` `WSOL/PUMP` pools entered `spot_filter` and `QuoteScheduler` before failing late at `static_gate` (`MintUnsafe`).
   - *Fix:* Consolidated extension classification into [`classify_mint_with_policy`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-pool-filter/src/static_gate.rs) and enforced it in [`discovery.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/discovery.rs) and [`curated.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/curated.rs), rejecting `TransferHook` (`authority != 0, program_id == 0`), unallowlisted hooks, missing `ExtraAccountMetaList` PDAs, `PermanentDelegate`, confidential extensions, and unknown TLV extensions before route construction.
2. **Fee Snapshot Incomplete / Missing Structured Freshness Provenance:**
   - *Root Cause:* In Phase 4, priority fees relied on async background refreshes with no per-status distinction, causing cold/stale routes to fall back (`25,000` / `100,000` lamports) while `jito-bundle-disabled` was not explicitly modeled as `not_applicable`, and no conditional sync path existed when `gross_profit > 0`.
   - *Fix:* Added 8-state [`PriorityFeeStatus`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/pricing.rs), overflow-safe CU-price conversion, `5,000ms` freshness gating (`5,000ms` default; `.env` overrides `freshness_threshold_ms=10,000ms`), `<=400ms` singleflight sync refresh only on `gross_profit_raw > 0 && !costs_complete` in [`evaluation.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/evaluation.rs), explicit `jito_tip_status="not_applicable"`, and `SCAN_FEE_DIAGNOSTIC_PROBE`.
3. **Full-Batch Singleflight Zero Hit Rate:**
   - *Root Cause:* Phase 4's `SingleflightCoordinator` keyed on `(url, sorted_full_key_list, min_context_slot)`. Because distinct 2-hop routes request distinct pool/bin/tick combinations alongside shared `WSOL`/vault/mint keys, runtime singleflight hit rate was `0` across `747` RPC requests (`432 + 315`).
   - *Fix:* Added `0ms`-eager key-level [`AccountKeyCoalescer`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/snapshot.rs) keyed by `(pubkey, provider_class, commitment, min_context_slot, encoding)` while keeping `Clock` strictly in-flight-only on `SNAPSHOT_SINGLEFLIGHT`.
4. **Conflated Worker Completion vs Harvest Accounting:**
   - *Root Cause:* Phase 4 counted scheduler worker completion separately from harvested results, obscuring whether completed worker jobs were harvested, snapshot-rejected, WS-discarded, or cancelled.
   - *Fix:* Added [`HarvestLifecycleAccounting`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/run/lifecycle.rs) with invariant checks preventing duplicate completions or invalid state transitions.

---

## 5. Token-2022 Extension Classification Matrix

Authoritative policy implemented in [`crates/arb-pool-filter/src/static_gate.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-pool-filter/src/static_gate.rs) (`TokenExtensionSupport` + `DexToken2022SupportPolicy::for_dex`):

| Token / Extension | Classification Condition | `TokenExtensionSupport` | Stage-0 Outcome | Final Adapter Gate Consistent? |
|---|---|---|---|---|
| **Classic SPL (`spl_token`)** | Initialized mint, owner == `spl_token::ID` | `Supported` | Admitted | Yes |
| **`TransferFeeConfig`** | Epoch fee parsed into integer `(current_bps, maximum_fee)` on Token-2022 DEXes (`Meteora-DLMM`, `DAMM-V2`, `Raydium-CLMM`, `Raydium-CPMM`) | `Supported` (rejected on classic-SPL-only venues like `Raydium-AMMv4`) | Admitted on T22 DEXes; modeled in swap math | Yes |
| **`TransferHook`** | `program_id == 0 && authority == 0` (revoked) | `Supported` | Admitted | Yes |
| **`TransferHook`** | `program_id == 0 && authority != 0` (unrevoked/unresolvable hook, e.g., `PUMP`) | `Unsafe` | **Rejected Stage-0 (`MintUnsafe`)** | Yes |
| **`TransferHook`** | `program_id != 0`, not allowlisted by target DEX adapter | `Unsupported` | **Rejected Stage-0 (`MintUnsafe`)** | Yes |
| **`TransferHook`** | `program_id != 0`, explicitly allowlisted (`allows_transfer_hook`) | `SupportedWithExtraAccounts` | Admitted ONLY if `ExtraAccountMetaList` PDA exists, owner matches `hook_program_id`, metas decode (`as_chunks`), & fit tx limits | Yes (verified in [`validate_transfer_hook_extra_account_metas`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-pool-filter/src/static_gate.rs)) |
| **`PermanentDelegate`** | `delegate != 0` and `!policy.allows_permanent_delegate` (default for all DEXes) | `Unsafe` | **Rejected Stage-0 (`MintUnsafe`)** — unresolved custody/clawback risk (e.g., `ANT`, `NVDAx`) | Yes |
| **`DefaultAccountState`** | `state == AccountState::Initialized` vs non-Initialized (`Frozen`) | `Supported` (if Initialized) / `Unsafe` (if Frozen) | Admitted if Initialized; **Rejected Stage-0 (`MintUnsafe`)** if Frozen | Yes |
| **`NonTransferable`** | Present on mint | `Unsafe` | **Rejected Stage-0 (`MintUnsafe`)** | Yes |
| **`Pausable`** | `paused == 0` vs `paused != 0` | `Supported` (if unpaused) / `Unsafe` (if paused) | Admitted if unpaused; **Rejected Stage-0** if paused | Yes |
| **`ConfidentialTransferMint` / `ConfidentialTransferFeeConfig`** | Present on mint | `Unsafe` | **Rejected Stage-0 (`MintUnsafe`)** — confidential amounts unmodelable in raw integer units | Yes |
| **`MintCloseAuthority`, `MetadataPointer`, `TokenMetadata`, `GroupPointer`, `TokenGroup`, `GroupMemberPointer`, `TokenGroupMember`, `InterestBearingConfig`, `ScaledUiAmount`, `ImmutableOwner`, `CpiGuard`, `Uninitialized`** | Passive / metadata / pointer / CPI / interest / scaled-UI extensions | `Supported` | Admitted on Token-2022 DEXes | Yes |
| **Unknown Future TLV Tag** | Well-formed TLV tag unrecognized by `spl-token-2022 8.0.1` (`reject_unknown_extensions=true`) | `Unknown` | **Rejected Stage-0 (`UnknownTokenExtension`)** | Yes |

*Note on Classic-SPL-only DEXes (`policy.classic_spl_only = true`, e.g., `Raydium-AMMv4` / `Raydium-Stable-AMM`):* Any `spl-token-2022` mint is classified `Unsupported` (`MintUnsafe`) in Stage-0 regardless of extensions.

---

## 6. Stage-0 vs Final Adapter Consistency

- **Unified Shared Classifier:** Both [`discovery::classify_mint_for_dex`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/discovery.rs) / [`curated::verify_curated_pools_onchain`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/curated.rs) and [`arb_pool_filter::evaluate_static`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-pool-filter/src/static_gate.rs) evaluate the same [`DexToken2022SupportPolicy`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-pool-filter/src/static_gate.rs) + [`classify_mint_with_policy`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-pool-filter/src/static_gate.rs) rules, preserving final adapter checks inside `arb-meteora-dlmm`, `arb-raydium`, and `arb-damm-v2` untouched.
- **Runtime Proof (`stage0_mint_hygiene` identical across Run A, Run B, Run C):**
  - `discovered`: **`10,664`** pools
  - `unique_mints_checked`: **`7,899`** (`mint_parsed`: **`7,899`**)
  - `extension_classified`: **`3,210`** Token-2022 mints classified
  - `rejected_by_extension`: **`1,406`** pools dropped before route construction (`0` `rejected_by_adapter`, `0` `rejected_by_missing_accounts`, `0` `rejected_by_allowlist_denylist`)
  - `eligible_for_route_construction`: **`9,258`** pools (`10,664 - 1,406`)
  - `admitted_to_scheduler`: **`46`** routes (Run A `curated`), **`140`** routes (Run B `targeted`), **`142`** routes (Run C `targeted`)
- **Offline Consistency Regression Tests Passing:** `stage0_and_static_gate_classify_extensions_identically` (in `arb-pool-filter`) and `stage0_rejected_pools_never_enter_kept_set_for_scheduler` (in `bot::scan_multi`).

---

## 7. Pools Rejected Before Scheduler Admission

Stage-0 rejected **`1,406`** pools by Token-2022 extension before any route construction or scheduler admission (`0` entered `QuoteScheduler`):

- **By DEX (`dropped_mint_rejected_by_dex` in Run A/B/C):**
  - `Raydium-CLMM`: **`1,007`**
  - `Meteora-DLMM`: **`274`**
  - `DAMM-V2`: **`63`**
  - `Raydium-CPMM`: **`62`**
- **Among the 8 Target Markets (`curated_market_funnel` in Run A):**
  - **`P0 WSOL/PUMP`**: `11` discovered -> **`11` rejected at Stage-0 (`hygiene_mint_rejected`)** -> `0` eligible, `0` routes constructed, `0` dispatched (`final_state: "unsupported_pool_configuration"`).
  - **`P1 ANT/USDC`**: `7` discovered -> **`7` rejected at Stage-0 (`hygiene_mint_rejected`)** -> `0` eligible, `0` routes constructed, `0` dispatched (`final_state: "unsupported_pool_configuration"`).
  - **`P1 NVDAx/SOL`**: `5` discovered -> **`5` rejected at Stage-0 (`hygiene_mint_rejected`)** -> `0` eligible, `0` routes constructed, `0` dispatched (`final_state: "unsupported_pool_configuration"`).

---

## 8. Priority Fee Source & Freshness Analysis

- **Configuration & Architecture (`pricing.rs` + `evaluation.rs`):**
  - Priority fee tracking implements `PriorityFeeStatus` (`live_observed`, `fresh_cached_observation`, `stale_observation`, `fallback_estimate`, `provider_unavailable`, `invalid_sample`, `budget_capped`, `missing_writable_accounts`).
  - Calculation uses overflow-safe `convert_cu_price_micro_lamports_with_cap` matching `arb-tx` ceiling integer math: $\lceil \text{cu\_price}_{\mu\text{lamports}} \times \text{cu\_limit} / 1{,}000{,}000 \rceil$.
  - Default freshness bound is `5,000ms` (with explicit `.env` configuration `freshness_threshold_ms=10000` observed in shadow runs).
  - **Jito Tip Handling:** When Jito bundling is disabled in shadow mode (`ENABLE_LIVE_SUBMIT=false`), `jito_tip_applicable=false` and `jito_tip_status="not_applicable"`, rather than misclassifying Jito as a missing fee.
  - **Cold Path vs Conditional Sync Path:** Cold/unprofitable evaluations read cached priority fee observations without blocking; ONLY candidates with `gross_profit_raw > 0 && !costs_complete` trigger a bounded `<=400ms` singleflight sync fetch on normalized `writable_accounts`, rebuilding one immutable `FeeSnapshot` before final net classification.
- **Observed Live Behavior Across Shadow Runs (`stderr` + `FeeDiagnosticProbe`):**
  - Background priority fee refreshes **did** return live mainnet observations during the runs:
    - **Run A (`25` refreshes):** `7` `live_observed` (`rpc-route-writable-fresh`, `150` samples) + `5` `live_observed` (`helius-priority-fee-api-veryHigh`, `1` sample) = **`12/25` (`48.0%`) live**; `6` `configured-cap-rpc-unavailable-cooldown`, `6` `configured-cap-rpc-unavailable`, `1` `stale_observation` (`rpc-route-writable-stale-cooldown`).
    - **Run B (`33` refreshes):** `8` `rpc-route-writable-fresh` + `7` `helius-priority-fee-api-veryHigh` = **`15/33` (`45.5%`) live**; `8` `configured-cap-rpc-unavailable`, `7` `configured-cap-rpc-unavailable-cooldown`, `3` `stale_observation`.
    - **Run C (`16` refreshes):** `3` `helius-priority-fee-api-veryHigh` + `1` `rpc-route-writable-fresh` = **`4/16` (`25.0%`) live**; `6` `configured-cap-rpc-unavailable`, `6` `configured-cap-rpc-unavailable-cooldown`.
  - **Diagnostic Probe Results (`SCAN_FEE_DIAGNOSTIC_PROBE=1`, 5 real route writable account sets per run):**
    - Run A (`409ms`), Run B (`818ms`), Run C (`815ms`) all recorded **`0/5` `costs_complete=true`**: Probe 1 hit `configured-cap-rpc-unavailable-cooldown` (status `provider_unavailable`), Probe 2 (Run B/C) hit `configured-cap-rpc-unavailable`, and Probes 2–5 / 3–5 hit `configured-cap-rpc-concurrency-saturated`.
    - **Root Cause Identified:** Mainnet RPC network RTT during the Phase 5 window measured **`678–1,125ms` p50**, exceeding the **`400ms` sync timeout**. Once the first timed-out background HTTP call occupied `MAX_CONCURRENT_PRIORITY_FEE_FETCHES = 2` (without aborting in-flight reqwest threads) or triggered provider cooldown, subsequent probe routes hit `configured-cap-rpc-concurrency-saturated` and correctly stayed `costs_complete=false`.

---

## 9. Fee Completeness Breakdown

Across all `route_reevaluated` stdout snapshots and `fee_diagnostic_probe` outputs in Runs A, B, and C:

| Run | Logged `route_reevaluated` Fee Snapshots | `fallback_estimate` (`costs_complete=false`) | `stale_observation` (`costs_complete=false`) | `live_observed` / `fresh_cached` (`costs_complete=true`) | `jito_tip_status` | `kamino_flash_loan_fee_source` | `ata_rent_deducted_from_route_profit` | `FeeDiagnosticProbe` (`costs_complete`) |
|---|---|---|---|---|---|---|---|---|
| **Run A (`curated`)** | `7` (`10` stdout JSON lines total; `7` w/ `fee_snapshot`) | `6` (`25,000` lamports flat fallback) | `1` (`25,000` lamports stale cache) | `0` (`0` gross-positive -> no sync refresh triggered) | `not_applicable` (`7/7`) | `on_chain_reserve` (`7/7`) | `false` (`7/7`) | `0/5` (`409ms`, `provider_unavailable`) |
| **Run B (`targeted`)** | `12` (`15` stdout JSON lines total; `12` w/ `fee_snapshot`) | `10` (`25,000` lamports flat fallback) | `2` (`72,257` lamports converted + `100,000` lamports budget-capped!) | `0` | `not_applicable` (`12/12`) | `on_chain_reserve` (`12/12`) | `false` (`12/12`) | `0/5` (`818ms`, `provider_unavailable`) |
| **Run C (`targeted`)** | `9` (`13` stdout JSON lines total; `9` w/ `fee_snapshot`) | `9` (`25,000` lamports flat fallback) | `0` | `0` | `not_applicable` (`9/9`) | `on_chain_reserve` (`9/9`) | `false` (`9/9`) | `0/5` (`815ms`, `provider_unavailable`) |

- Notice in Run B that **`72,257`** and **`100,000`** lamports came from real converted CU-price observations whose cached age had expired past freshness, so the gate tagged them **`stale_observation`** and set **`costs_complete=false`** rather than misreporting them as live.
- Every run maintained `base_fee_lamports=5000`, `kamino_loanable_mints=1` (WSOL-only), `kamino_loanable_reserves=8`, `ata_rent_deducted_from_route_profit=false`, and `net_profit_raw=null` whenever `costs_complete=false`.

---

## 10. Fee Snapshot Immutability Evidence

- [`evaluation.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/evaluation.rs) constructs a single [`ExternalCostQuote`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/pricing.rs) before `run_sizing`; only if `convergence.plan.gross_profit_raw > 0 && !cost_quote.costs_complete` does it perform one bounded sync refresh, build a new immutable `ExternalCostQuote`, and re-run `run_sizing` end-to-end against that single snapshot (never mutating priority fee or Jito tip mid-sizing or mixing gross vs net snapshots).
- Deterministic unit tests in `pricing.rs` (`phase5_fee_snapshot_immutability_keeps_gross_and_net_consistent`, `phase5_priority_fee_cu_conversion_rounding_cap_and_overflow`, `phase5_jito_disabled_is_not_applicable_and_fallback_never_completes_costs`, `phase5_stale_sample_fails_completeness_and_requires_fresh_observation`, plus Kamino per-reserve fee tests) all pass (`30/30` pricing tests).

---

## 11. RPC Coalescer Architecture

Implemented in [`apps/bot/src/scanner/scan_multi/snapshot.rs`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/snapshot.rs):

- **Two Strict Separation Tiers:**
  1. **`CLOCK_SYSVAR_ID` (`SNAPSHOT_SINGLEFLIGHT`):** Strictly in-flight-only deduplicated with **`clock_temporal_cache_enabled: false`**. `Clock` is never coalesced into stale/cached responses across evaluations.
  2. **Account-Key Requests ([`AccountKeyCoalescer`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/snapshot.rs)):** Keyed by `(pubkey, provider_class, commitment, min_context_slot, encoding)` with **0ms artificial batching delay** (`0ms Eager`).
- **Execution Flow:**
  - Any arriving route batch immediately attaches waiters to compatible in-flight keys.
  - Missing keys (only) are chunked into `getMultipleAccounts` batches of **`<=100` keys**, respecting provider rate limits and bounded concurrency.
  - `KeyWaiterGuard` ensures cancelling consumer *A* decrements reference count and drops only consumer *A*'s handle without poisoning or aborting consumer *B*; upstream cancel only occurs if zero waiters remain.
  - **Coherence Post-Checks:** Every key result retains `provider`, `context_slot`, account revision/fingerprint, and fetch timestamp; mismatches against consumer slot/revision requirements increment `context_slot_mismatch_count` / `revision_mismatch_count` and trigger coherent re-fetch (`0` silent revision mixing).

---

## 12. Partial Overlap Examples (Observed Runtime Evidence)

- **Run A (`curated`):** Across `17,000` account-level requests (`8,489` unique keys), **`58` partial overlap events** attached **`58` coalesced waiters** to compatible in-flight key fetches, avoiding **`733` redundant account fetches** (`coalescing_hit_count: 733`).
- **Run B (`targeted`):** Across `12,866` account-level requests (`8,993` unique keys), **`56` partial overlap events** served **`56` coalesced waiters**, saving **`257`** key fetches (`coalescing_hit_count: 257`).
- **Run C (`targeted`):** Across `10,600` account-level requests (`8,603` unique keys), **`30` partial overlap events** served **`30` coalesced waiters**, saving **`132`** key fetches (`coalescing_hit_count: 132`).
- Note: Full-batch identical singleflight hits remained `0` in all 3 runs (`singleflight_dedup_hits: 0`), confirming why key-level partial-overlap coalescing was necessary (since distinct 2-hop routes rarely match on 100% of their sorted key lists, e.g., `[pool_A, vault_1, vault_2, mint_X]` vs `[pool_B, vault_1, vault_2, mint_Y]`, yet overlap heavily on shared pools, vaults, and mints).

---

## 13. Before / After RPC Request Counts

Comparable configuration (`4` workers, `120s` watch + `45s` drain, `SCAN_SIMULATE=0`):

| Metric | Phase 4 Run A (`curated`) | Phase 4 Run B (`targeted`) | Phase 5 Run A (`curated`) | Phase 5 Run B (`targeted`) | Phase 5 Run C (`targeted` repeat) |
|---|---|---|---|---|---|
| **Full-batch singleflight hits** | `0` | `0` | `0` (`Clock` only) | `0` (`Clock` only) | `0` (`Clock` only) |
| **Key-level coalescing hits** | *N/A (not present)* | *N/A* | **`733`** | **`257`** | **`132`** |
| **Partial overlap waiters** | *N/A* | *N/A* | **`58`** | **`56`** | **`30`** |
| **Coalescer batch requests** | *N/A* | *N/A* | `334` | `275` | `200` |
| **Total RPC provider requests** | `432` | `315` | **`337`** (**`-22.0%`** vs P4-A) | **`278`** (**`-11.7%`** vs P4-B) | **`203`** (**`-35.6%`** vs P4-B) |
| **Avg / Max batch size** | — | — | `52.91` / `100` | `47.47` / `100` | `53.67` / `100` |
| **Account-level requests / Unique keys** | — | — | `17,000` / `8,489` | `12,866` / `8,993` | `10,600` / `8,603` |
| **Provider split (Helius / Solami / Alchemy)** | `347 / 14 / 71` | `289 / 9 / 17` | `197 / 64 / 76` | `211 / 20 / 47` | `181 / 11 / 11` |

*Context caveat for apples-to-apples comparison:* During Phase 5, upstream mainnet RPC RTT was **4–7x slower** than Phase 4 (`678–1,125ms` p50 vs `122–158ms` p50), so workers completed fewer evaluations per 120s window (`7–12` exact quotes vs `34–49`), making per-exact-quote ratios higher despite lower total RPC request counts.

---

## 14. Unique Account Fetches per Exact Quote

From [`rpc_efficiency`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/apps/bot/src/scanner/scan_multi/run/entry.rs):

| Metric (`_x100` integer telemetry) | Phase 4 Run A / Run B (computed `total_req / eval`) | Phase 5 Run A (`curated`) | Phase 5 Run B (`targeted`) | Phase 5 Run C (`targeted`) |
|---|---|---|---|---|
| **Accepted evaluations / Exact quotes completed** | `34` eval / `49` eval | `10` / `7` | `15` / `12` | `13` / `9` |
| **RPC requests / accepted evaluation** | `12.71` / `6.43` | `33.70` (`3370`) | `18.53` (`1853`) | `15.61` (`1561`) |
| **RPC requests / completed exact quote** | — (conflated in P4) | **`48.14`** (`4814`) | **`23.16`** (`2316`) | **`22.55`** (`2255`) |
| **Unique account fetches / accepted evaluation** | *N/A* | `848.90` (`84890`) | `599.53` (`59953`) | `661.76` (`66176`) |
| **Unique account fetches / completed exact quote** | *N/A* | **`1,212.71`** (`121271`) | **`749.41`** (`74941`) | **`955.88`** (`95588`) |

Why `rpc_requests_per_exact_quote` remained `22.55–48.14` despite `-11.7%` to `-35.6%` lower total RPC requests:
1. External RPC p50 latency (`835–1,125ms`) caused **`56.7%–82.8%`** of harvested jobs to become `stale_discarded` mid-flight under live WS slot updates (plus `663` coherent `context_slot_mismatch_count` re-fetches in Run A).
2. Each `exact_quote_completed` denominator excludes `stale_discarded`, `snapshot_rejected` (`3–4`), `cancelled` (`9–29`), and initial `spot_filter` hydration fetches.

---

## 15. Slot / Revision Coherence Evidence

- **`context_slot_mismatch_count` (Enforced Fail-Closed Coherent Re-fetch):**
  - Run A: `663` | Run B: `43` | Run C: `86`
  - Whenever an in-flight coalesced key response had `context_slot` incompatible with another consumer's `min_context_slot`, the consumer refused the mismatched result and issued a coherent fetch instead of mixing slots.
- **`revision_mismatch_count` & Cancelled Consumer Isolation:**
  - `revision_mismatch_count`: `11` (Run A), `1` (Run B), `4` (Run C).
  - `cancelled_consumers`: `8` (Run A), `4` (Run B), `3` (Run C) — with **`0` `cancelled_upstream_requests`** and zero poisoning of surviving waiters.
- **`missing_account_count`:** `152` (Run A), `109` (Run B), `54` (Run C), properly mapped to `snapshot_rejected` (`3` Run A, `3` Run B, `4` Run C) rather than consumed silently.
- **`all_quote_accounts_same_slot` / WS invalidations:** All accepted quotes satisfied snapshot slot/revision checks (`3` accepted by revision + `7` newer slot in Run A; `6+9` in Run B; `6+7` in Run C); zero stale snapshots were converted into valid quotes.

---

## 16. Clock Caching Verification

- `rpc_singleflight_and_concurrency.clock_temporal_cache_enabled: false` in Run A, Run B, and Run C.
- `clock_fetch_rpc` executed **`3` live RPC calls** per run (`p50`: `2,813.69ms` Run A, `1,619.09ms` Run B, `1,427.72ms` Run C), routed strictly through `SNAPSHOT_SINGLEFLIGHT` (in-flight-only deduplication), never reused across temporal windows.
- Verified offline by `singleflight_deduplicates_concurrent_identical_batches_without_temporal_caching` in `snapshot.rs`.

---

## 17. Candidate Lifecycle & Harvest Accounting

All counters come directly from `harvest_accounting` and `quote_scheduler`:

| Lifecycle Counter | Run A (`curated`) | Run B (`targeted`) | Run C (`targeted`) |
|---|---|---|---|
| `worker_started` | `66` | `68` | `35` |
| `worker_completed` | `64` | `68` | `31` |
| `cancelled` (scheduler/revision) | `29` | `21` | `9` |
| `queue_expired` | `0` | `0` | `0` |
| **`harvested`** | **`58`** | **`68`** | **`30`** |
| `stale_discarded` | `48` (`82.8%` of harvested) | `53` (`77.9%` of harvested) | `17` (`56.7%` of harvested) |
| **`accepted`** (`harvested - stale_discarded`) | **`10`** | **`15`** | **`13`** |
| `snapshot_rejected` | `3` | `3` | `4` |
| **`exact_quote_completed`** (`accepted - snapshot_rejected`) | **`7`** | **`12`** | **`9`** |
| `gross_positive` / `gross_unprofitable` | `0` / `7` | `0` / `12` | `0` / `9` |
| `net_positive` / `net_unprofitable` / **`fee_incomplete`** | `0` / `0` / **`7`** | `0` / `0` / **`12`** | `0` / `0` / **`9`** |
| `terminal_reasons` | `stale_discarded: 48, fee_incomplete: 7, marginal_spread: 2, price_impact_limit_exceeded: 1` | `stale_discarded: 53, fee_incomplete: 12, marginal_spread: 2, unclassified: 1` | `stale_discarded: 17, fee_incomplete: 9, marginal_spread: 3, unclassified: 1` |
| **`duplicate_completion_detected`** | **`0`** | **`0`** | **`0`** |
| **`invalid_transition_detected`** | **`0`** | **`0`** | **`0`** |
| **`accounting_invariant_holds`** | **`true`** | **`true`** | **`true`** |

Every completed worker evaluation is strictly accounted for: `accepted + stale_discarded == harvested` (`10+48=58`, `15+53=68`, `13+17=30`) and `exact_quote_completed + snapshot_rejected == accepted` (`7+3=10`, `12+3=15`, `9+4=13`).

---

## 18. Per-Market Exact Quote Results (Target Markets)

### Run A (`curated`) 12-Metric Funnel (`curated_market_funnel` + `quote_scheduler.per_market`)

| Prio | Market | Disc. | Ver. | Supp. | Elig. | Routes | Queued | Disp. (Sched) | Snap. | Exact Comp. (Sched) | Fast-Rej | GP / NP / Exec | Terminal State / Outcome |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| P0 | **SOL/USDC** | 55 | 55 | 55 | 55 | 16 | 13 | 7 (`20`) | 1 | `6` | `11` | 0 / 0 / 0 | `price_impact_limit_exceeded` |
| P0 | **SOL/USDT** | 11 | 11 | 11 | 11 | 16 | 16 | 10 (`14`) | 1 | `8` | `5` | 0 / 0 / 0 | `exact_quote_completed` (`UNPROFITABLE_GROSS`) |
| P0 | **JUP/SOL** | 21 | 21 | 21 | 21 | 16 | 6 | 4 (`9`) | 3 | `3` | `6` | 0 / 0 / 0 | `scheduled` (`9` sched dispatches, `3` exact comp, `6` fast-rej) |
| P0 | **WBTC/SOL** | 19 | 19 | 19 | 19 | 16 | 7 | 5 (`9`) | 2 | `3` | `4` | 0 / 0 / 0 | `exact_quote_completed` (`UNPROFITABLE_GROSS`) |
| P0 | **ZEC/SOL** | 11 | 11 | 11 | 11 | 16 | 4 | 4 (`14`) | 2 | `9` | `3` | 0 / 0 / 0 | `exact_quote_completed` (`marginal_spread`) |
| P0 | **WSOL/PUMP** | 11 | 11 | **0** | **0** | **0** | **0** | **0** (`0`) | **0** | **0** | **0** | 0 / 0 / 0 | **`unsupported_pool_configuration`** (`hygiene_mint_rejected: 11`) |
| P1 | **ANT/USDC** | 7 | 7 | **0** | **0** | **0** | **0** | **0** (`0`) | **0** | **0** | **0** | 0 / 0 / 0 | **`unsupported_pool_configuration`** (`hygiene_mint_rejected: 7`) |
| P1 | **NVDAx/SOL** | 5 | 5 | **0** | **0** | **0** | **0** | **0** (`0`) | **0** | **0** | **0** | 0 / 0 / 0 | **`unsupported_pool_configuration`** (`hygiene_mint_rejected: 5`) |

- **Sample Completed Gross Profit Values (`stdout` `route_reevaluated`):**
  - Run A (`10` events): `-5,229` to `-701,354` lamports (`UNPROFITABLE_GROSS`), plus `3` `quote_rejected` (e.g., `marginal_spread`).
  - Run B (`15` events): `-4,794` to `-28,071` lamports (`UNPROFITABLE_GROSS`), plus `quote_rejected`. Curated scheduler `per_market`: `SOL/USDC` (`7` disp / `4` comp / `3` fast-rej), `SOL/USDT` (`3`/`1`/`2`), `JUP/SOL` (`1`/`1`/`0`), `WBTC/SOL` (`1`/`1`/`0`), `ZEC/SOL` (`2`/`2`/`0`).
  - Run C (`13` events): `-367` (`Raydium-CLMM->Raydium-CLMM`), `-1,645` (`DAMM-V2->Raydium-CLMM`), `-2,005` (`Meteora-DLMM->Meteora-DLMM`), `-4,794`, `-6,791`, `-7,070`, `-18,637`, `-28,071` lamports (`UNPROFITABLE_GROSS`). Curated scheduler `per_market`: `SOL/USDC` (`5`/`1`/`3`), `SOL/USDT` (`1`/`0`/`1`), `ZEC/SOL` (`1`/`1`/`0`).

---

## 19. Performance Comparison (CPU vs Network, Phase 4 vs Phase 5)

Workers fixed at **`4`** (`Scope Lock #4`). All `p50 / p95 / p99` timings observed directly from `stage_latency`, `quote_scheduler`, `worker_utilization`, and `ws_account_*`:

| Metric | Phase 4 Run A (`curated`) | Phase 4 Run B (`targeted`) | Phase 5 Run A (`curated`) | Phase 5 Run B (`targeted`) | Phase 5 Run C (`targeted`) |
|---|---|---|---|---|---|
| `monitored_pool_count` | `160` | `9,314` | **`140`** (`-20` Stage-0) | **`9,258`** (`-56` Stage-0) | **`9,258`** |
| `provider_selection_cpu` p50 | `2 µs` | `2 µs` | `2 µs` (`4 µs` p99) | `2 µs` (`61 µs` p99) | `2 µs` (`5 µs` p99) |
| `snapshot_assembly_cpu` p50 | `23 µs` | `20 µs` | `24 µs` (`304 µs` p99) | `19 µs` (`136 µs` p99) | `20 µs` (`91 µs` p99) |
| `snapshot_validation_cpu` p50 | `39 µs` | `42 µs` | **`20 µs`** | **`19 µs`** | **`22 µs`** |
| `quote_execution_cpu` p50 | `205.53 ms` | `99.17 ms` | **`52.54 ms`** | **`29.44 ms`** | **`31.12 ms`** |
| `account_batch_fetch_rpc` p50 / p95 (Network) | `157.99 / 1,075.9 ms` | `122.29 / 1,138.5 ms` | **`1,124.73 / 6,197.8 ms`** | **`678.33 / 4,521.0 ms`** | **`834.76 / 5,026.8 ms`** |
| `clock_fetch_rpc` p50 (Network, `n=3`) | `392.05 ms` | `277.89 ms` | `2,813.69 ms` | `1,619.09 ms` | `1,427.72 ms` |
| `quote_queue_wait` p50 / p95 | `456.6 / 2,460.8 ms` | `361.7 / 1,175.8 ms` | `2,872.0 / 14,262.1 ms` | `2,259.9 / 18,876.7 ms` | `1,401.6 / 19,730.7 ms` |
| `quote_scheduler_wait` p50 / p95 | `0.15 / 12,198.8 ms` | `2,934.6 / 31,705.2 ms` | `4,247.8 / 63,887.5 ms` | `477.5 / 31,314.6 ms` | **`0.037`** / `22,270.1 ms` |
| `execution` (end-to-end job) p50 / p95 | `676.9 / 3,269.6 ms` | `644.1 / 3,002.1 ms` | `11,768.6 / 39,035.6 ms` | `4,514.6 / 18,908.7 ms` | — |
| `worker_utilization` (`busy_ms` / permille) | `137,253 ms` (`18.7%`) | `94,969 ms` (`12.3%`) | `587,374 ms` (**`78.7%`**) | `362,122 ms` (**`46.1%`**) | `247,760 ms` (**`30.6%`**) |
| Exact quotes / min (over ~120s watch; harvested exact vs P4) | `~17/min` (P4 `34` eval) | `~24.5/min` (P4 `49` eval) | `3.5/min` (`7` eq / `10` acc) | `6.0/min` (`12` eq / `15` acc) | `4.5/min` (`9` eq / `13` acc) |
| `stale_discarded / harvested` | `99 / 139 = 71.2%`* | `56 / 105 = 53.3%`* | `48 / 58 = 82.8%` | `53 / 68 = 77.9%` | `17 / 30 = 56.7%` |
| WS notifications / confirmed / reconnects | `— / — / 0` | `2,185 / 800 / 0` | `1,655 / 202 / 0` | `1,939 / 347 / 0` | `2,204 / 384 / 0` |

*\*Note: Phase 4 lacked separate `harvested` accounting and used `stale_discarded / completed_jobs`. Also note CPU quoting (`quote_execution_cpu`: `29–53 ms` p50) got **2–4x faster** in Phase 5 after pruning heavy Token-2022/PUMP candidates, while wall-clock `worker_utilization` (`30.6%–78.7%`) rose purely because workers blocked longer waiting on `678–1,125 ms` p50 upstream RPC responses.*

---

## 20. Test & Clippy Results

All verification gates were run after the final code edit cleanly with zero modifications afterwards:

- `cargo fmt --all -- --check`: **PASS** (exit `0`)
- `cargo clippy --workspace --all-targets -- -D warnings`: **PASS** (exit `0`, `0` warnings)
- `cargo test --workspace` ([`workspace-test.log`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase5-20261230/workspace-test.log)): **PASS** (exit `0`) — **`1,539` passed, `0` failed, `2` ignored** (`+11` net tests over Phase 4's `1,528`).
- **Focused Crate & Module Suites (all `0` failed):**
  - `cargo test -p arb-pool-filter`: **`55` passed, `0` failed**
  - `cargo test -p arb-config`: **`50` passed (`48 + 2`), `0` failed**
  - `cargo test -p arb-tx`: **`70` passed (`48 + 12 + 10`), `0` failed** (offline v1 builder checks intact)
  - `cargo test -p bot --bin scan_multi` focused runs: `mint_hygiene` (`6/6`), `pricing` (`30/30`), `coalesc` (`6/6`), `cancelled_consumer` (`1/1`), `lifecycle` (`8/8`), `phase5_` (`4/4`)
  - `cargo build --release -p bot --bin scan_multi`: **PASS** (exit `0`)

---

## 21. Shadow Configuration Evidence

Verified from actual runtime process environment in [`shadow-run-metadata.json`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase5-20261230/shadow-run-metadata.json) (`3/3` runs exited `0`, total wall runtime `845.54s`):

| Run | Start -> End (UTC) | Elapsed | Mandatory Safety Flags Verified in Process Env | Report & Log Artifacts |
|---|---|---|---|---|
| **Run A (`curated`)** | `17:36:35` -> `17:41:25` | `289.96s` | `APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta`, `SCAN_SIMULATE=0`, `SCAN_CURATED_MARKETS=1`, `SCAN_WATCH_SECONDS=120`, `SCAN_FINAL_DRAIN_TIMEOUT_SECONDS=45`, `SCAN_FEE_DIAGNOSTIC_PROBE=1` | [`runA-curated-report.json`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase5-20261230/runA-curated-report.json), [`.stdout`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase5-20261230/runA-curated.stdout.log), [`.stderr`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase5-20261230/runA-curated.stderr.log) |
| **Run B (`targeted`)** | `17:41:25` -> `17:45:53` | `268.56s` | Same safety flags; `SCAN_CURATED_MARKETS=0`, `SCAN_INVENTORY_MODE=targeted`, `SCAN_WATCH_SECONDS=120`, `SCAN_FINAL_DRAIN_TIMEOUT_SECONDS=45`, `SCAN_FEE_DIAGNOSTIC_PROBE=1` | [`runB-targeted-report.json`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase5-20261230/runB-targeted-report.json), [`.stdout`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase5-20261230/runB-targeted.stdout.log), [`.stderr`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase5-20261230/runB-targeted.stderr.log) |
| **Run C (`targeted` repeat)** | `17:45:53` -> `17:50:40` | `287.02s` | Identical to Run B (`SCAN_CURATED_MARKETS=0`, `SCAN_INVENTORY_MODE=targeted`, `120s` + `45s`) | [`runC-targeted-report.json`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase5-20261230/runC-targeted-report.json), [`.stdout`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase5-20261230/runC-targeted.stdout.log), [`.stderr`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase5-20261230/runC-targeted.stderr.log) |

Automated regex scan across every file in [`artifacts/phase5-20261230/`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/artifacts/phase5-20261230) found **`0` secret/API-key/credential leaks** (`Secret hits: []`).

---

## 22. Remaining Risks

1. **`400ms` Sync Priority-Fee Timeout vs Real RPC Tail Latency (`>678ms`) & Semaphore Saturation (`MAX_CONCURRENT_PRIORITY_FEE_FETCHES=2`):** Under degraded/high-latency public/shared RPC periods (`678–1,125ms` p50), synchronous `<=400ms` fee probes time out and background HTTP threads hold both semaphore slots, causing subsequent probes to hit `configured-cap-rpc-concurrency-saturated` and `costs_complete=false`.
2. **Coherent Cross-Worker Context-Slot Churn:** `context_slot_mismatch_count=663` in Run A shows concurrent routes arriving closely in time still specify slightly differing `min_context_slot` floors across fast-advancing Solana slots, forcing coherent separate RPC fetches rather than sharing stale slots.
3. **WS Stale Discard Pressure Under High Network RTT:** With `0ms` Clock caching preserved (by requirement) and `678–1,125ms` RPC RTT (>1.5–2.5 Solana slots), `56.7%–82.8%` of harvested evaluations are validly discarded due to concurrent WS updates — a network-latency physics limit rather than a CPU bottleneck (`quote_execution_cpu` is only `29–53ms`).
4. **End-to-End `TransferHook` Extra Account Execution Unexercised Live:** Although [`validate_transfer_hook_extra_account_metas`](file:///C:/Users/azoozz/Projects/SOLANA-HFT/crates/arb-pool-filter/src/static_gate.rs) is verified by offline deterministic tests, no mainnet allowlisted active `TransferHook` pool existed to exercise live swap settlement (`PUMP` has `program_id=0`).
5. **`unclassified` Terminal Reason (`1` in Run B & `1` in Run C):** A single snapshot rejection per targeted run mapped to `unclassified` in `harvest_accounting.terminal_reasons` (missing account `missing from coherent snapshot` phrasing).

---

## 23. NOT VERIFIED Items

- **`costs_complete=true` Under Live `gross_positive` Trigger:** Zero `gross_positive` routes occurred in Runs A–C, and all `5` probe calls per run in `FeeDiagnosticProbe` hit `provider_unavailable` under `400ms` timeout / `678–1,125ms` RPC RTT (`>0` live background refreshes succeeded during watch, proving the endpoint works asynchronously, yet live end-to-end `costs_complete=true` on a real route remains **`NOT VERIFIED`**).
- **Live Transaction Simulation (`SCAN_SIMULATE=1`):** Explicitly prohibited (`SCAN_SIMULATE=0`). **`NOT VERIFIED`**.
- **Transaction Signing & Live Submission (`SIGNER_BACKEND`, Jito Bundles, Mainnet Landing):** Explicitly prohibited. **`NOT VERIFIED`**.
- **Live Profitable Execution / Slippage Settlement:** Zero profitable opportunities existed (`0` gross-positive). **`NOT VERIFIED`**.
- **Live Allowlisted `TransferHook` End-to-End Swap Simulation:** Only offline deterministic PDA + extra-account-meta resolution tests passed. **`NOT VERIFIED`**.

---

## 24. Recommendation for the Next Phase

1. **Keep Simulation and Mainnet Submission Locked (Do NOT Enable Yet):** Do not authorize `SCAN_SIMULATE=1` or live execution until `FeeDiagnosticProbe` achieves fresh `costs_complete=true` observations reliably against live writable accounts.
2. **Targeted Infrastructure & Priority-Fee Fix Before Simulation Gate:**
   - Benchmark RPC endpoint health / dedicated staked-QoS RPC throughput (restoring `getMultipleAccounts` RTT from `678–1,125ms` back under `<150ms`) so sync fee probes (`<=400ms`) and coherent multi-account snapshots don't expire mid-slot.
   - Decouple or abort timed-out HTTP requests cleanly (or allow background fee warmer results within `5,000ms` on top active WSOL bridge writable sets without starving `MAX_CONCURRENT_PRIORITY_FEE_FETCHES=2`).
   - Map `required quote account missing from coherent snapshot` cleanly out of `unclassified` in `harvest_accounting`.

---

## Section 15 — Final Engineering Decision

### Explicit Answers to the 17 Required Questions

1. **Are unsupported Token-2022 configurations rejected before scheduler admission?** **Yes (`PASS`).** `1,406` pools were rejected in Stage-0 (`WSOL/PUMP` `11/11`, `ANT/USDC` `7/7`, `NVDAx/SOL` `5/5`), reaching `0` routes and `0` scheduler dispatches.
2. **Are supported configurations classified correctly?** **Yes (`PASS`).** `3,210` Token-2022 mints were classified without blanket rejection; supported extensions (`TransferFeeConfig`, `DefaultAccountState::Initialized`, unpaused `Pausable`, passive metadata/interest/ScaledUiAmount) remained eligible across `9,258` pools (`55/55` tests in `arb-pool-filter`).
3. **Is TransferHook support proven end-to-end where enabled?** **PARTIAL (`Offline PASS / Live NOT VERIFIED`).** Allowlisted hooks require valid `ExtraAccountMetaList` PDA + owner verification (proven by unit tests), `program_id=0, authority!=0` (`PUMP`) is rejected Stage-0 (`11/11`), and no allowlisted live `TransferHook` pool exists in runtime execution (`NOT VERIFIED` end-to-end live).
4. **Are priority fee observations fresh and candidate-specific?** **PARTIAL (`PASS` offline / `Mixed` live).** Background polling collected live candidate-writable observations (`12/25` Run A, `15/33` Run B, `4/16` Run C), using route-derived writable keys (`7` keys), yet cold/sync probes hit `provider_unavailable` under `400ms` timeout vs `>678ms` RPC RTT.
5. **Are fallbacks prevented from falsely completing fee snapshots?** **Yes (`PASS`).** Every fallback (`fallback_estimate`) and stale sample (`stale_observation`, including `72,257` & `100,000` lamports in Run B) strictly set `costs_complete=false`.
6. **Is `costs_complete=true` supported by evidence?** **FAIL / NOT VERIFIED Live.** Deterministic tests verify `costs_complete=true` only with fresh live samples (`30/30` pricing tests), while live shadow runs produced `0` `costs_complete=true` evaluations (`0` `gross_positive` triggers and `0/15` passing probes under `>678ms` RPC RTT cooldown/saturation).
7. **Does key-level RPC coalescing work for partial account-set overlap?** **Yes (`PASS`).** Runtime partial overlaps fired `58` (Run A), `56` (Run B), and `30` (Run C) times, achieving `733`, `257`, and `132` key coalescing hits (vs `0` full-batch hits).
8. **How many RPC requests were saved?** **Batch requests fell by `95` in Run A (`432 -> 337`, `-22.0%`), `37` in Run B (`315 -> 278`, `-11.7%`), and `112` in Run C (`315 -> 203`, `-35.6%`)**, while key-level coalescing directly avoided **`1,122`** redundant key fetches (`733 + 257 + 132`) across the 3 runs under an altered (`4–7x` slower) RPC latency regime.
9. **Did RPC requests per exact quote decrease?** **No (`FAIL` / Higher in Phase 5 due to external RPC RTT spike & stricter denominator).** Measured `rpc_requests_per_exact_quote` was `48.14` (Run A), `23.16` (Run B), and `22.55` (Run C) because `678–1,125ms` RPC RTT drove `56.7%–82.8%` stale discards and `43–663` coherent slot-mismatch re-fetches, compressing the completed exact-quote denominator (`7–12` vs Phase 4's `34–49` total evals).
10. **Did stale discard ratio improve under comparable conditions?** **No (`FAIL` / External RPC degradation prevented apples-to-apples latency parity).** `stale_discarded / harvested` measured `82.8%` (Run A), `77.9%` (Run B), `56.7%` (Run C) vs `71.2%` / `53.3%` in Phase 4, directly tracking the `678–1,125ms` vs `122–158ms` RPC network latency jump.
11. **Is Clock still in-flight-only deduplicated?** **Yes (`PASS`).** `clock_temporal_cache_enabled: false` in all 3 runs; `3` live `Clock` RPC fetches per run (`1,428–2,814ms` p50).
12. **Are all slot/revision coherence checks preserved?** **Yes (`PASS`).** `context_slot_mismatch_count` (`663` / `43` / `86`), `revision_mismatch_count` (`11` / `1` / `4`), and `missing_account_count` (`152` / `109` / `54`) all failed closed with `0` incoherent snapshot consumptions.
13. **Is candidate lifecycle accounting complete?** **Yes (`PASS`).** `accounting_invariant_holds=true`, `duplicate_completion_detected=0`, `invalid_transition_detected=0` across all 3 runs (`58`, `68`, `30` harvested).
14. **Were gross-positive opportunities discovered?** **No (`0` in Runs A, B, and C).**
15. **Were net-positive opportunities discovered?** **No (`0` in Runs A, B, and C).**
16. **Is transaction builder validation still independently passing?** **Yes (`PASS` Offline Only).** `cargo test -p arb-tx` passed `70/70` deterministic v1 builder, meta-ordering, and size/account-bound tests.
17. **Is simulation-only validation justified?** **No (`NOT JUSTIFIED`).** Requires reliable live `costs_complete=true` attainment (fixing sync timeout/provider RTT saturation first) and genuine `gross_positive` signal plus separate explicit authorization.

---

### Separated Readiness Verdicts (`PASS` / `FAIL` / `NOT VERIFIED`)

| Gate / Dimension | Verdict | Evidence & Rationale |
|---|---|---|
| **Token-2022 safety readiness** | **PASS (Shadow)** | `1,406` unsupported pools (`WSOL/PUMP` `11/11`, `ANT/USDC` `7/7`, `NVDAx/SOL` `5/5`) blocked Stage-0 (`0` admitted to scheduler); `3,210` T22 mints classified consistently (`55/55` tests). |
| **Fee completeness readiness** | **FAIL (Live `costs_complete`)** / **PASS (Fail-Closed Safety)** | Fallbacks & stale samples strictly blocked from `costs_complete=true`; Jito properly marked `not_applicable`; however, live `400ms` sync probe failed `15/15` checks (`provider_unavailable` / cooldown / concurrency saturated under `>678ms` RPC RTT). |
| **RPC throughput readiness** | **PARTIAL (`PASS` Coalescing Mechanics / `FAIL` Net Latency)** | Key-level partial-overlap coalescing delivered `1,122` hits (`733+257+132`) with `0` Clock caching and coherent slot checks, yet upstream `678–1,125ms` RPC p50 kept `rpc_requests_per_exact_quote` elevated (`22.55–48.14`). |
| **Quote freshness readiness** | **PARTIAL / FAIL (Network-Limited)** | Zero incoherent/stale snapshots accepted (`accounting_invariant_holds=true`), but `56.7%–82.8%` stale discard churn remains under multi-slot HTTP RPC latency. |
| **Market coverage readiness** | **PASS (Curated Scope Locked)** | All `8` P0/P1 target markets accounted for cleanly (`SOL/USDC`, `SOL/USDT`, `JUP/SOL`, `WBTC/SOL`, `ZEC/SOL` evaluated; `WSOL/PUMP`, `ANT/USDC`, `NVDAx/SOL` rejected Stage-0). |
| **Transaction builder readiness** | **PASS (Offline Only)** / **NOT VERIFIED (Live RPC)** | `70/70` deterministic offline v1 `arb-tx` tests pass; live RPC ALTs/simulation unexecuted. |
| **Simulation readiness** | **FAIL / NOT JUSTIFIED (Disabled)** | `SCAN_SIMULATE=0` locked; zero `gross_positive` routes and live fee probes incomplete (`costs_complete=false`); separate explicit authorization required later. |
| **Mainnet submission readiness** | **NOT READY (`FAIL`)** | `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SCAN_SIMULATE=0` enforced; zero simulation, zero signing, zero positive net EV. |
