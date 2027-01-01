# SOLANA-HFT — Phase 20: Prioritized Remediation Plan (NOT YET APPLIED)

**Date:** 2026-12-31
**Gate:** Phase 10 code modifications are **HELD** pending explicit approval of this plan. Zero existing code files have been altered.

---

## P0 — Correctness, Fee Completeness & Sizing Coverage

### P0-1: Fix stale certified-snapshot acceptance & optional-account certification (`RC-04`)
- **Affected:** `quote_workers.rs:465-490` (`quote_result_freshness_with_certification`), `evaluation.rs:932-943` (`cert_required_keys`), `immutable_snapshot.rs:149-162` (`CaptureContext::from_live`), `evaluation.rs:1168,1187,2356-2361` (`ExactQuoteSpanGuard`).
- **Current behavior:** Accepts any `CertifiedImmutableSnapshot` with `same_slot == true` regardless of `result_quote_slot` vs `latest_update_slot`, clearing `dirty_routes`. Excludes optional accounts from `cert_required_keys`. Disables `require_healthy_subscription` and `require_known_integrity`. Marks marginal-reject and quote-end-expired spans as success.
- **Expected behavior:** Require `quote_slot >= latest_update_slot` (or retain `dirty_routes` for follow-up refresh while recording the certified historical quote); certify every account actually passed into `view` (including loaded optional accounts); record failed/expired span statuses accurately.
- **Tests:** Unit test asserting an older certified snapshot never clears a newer `dirty_routes` mark; test asserting corrupt optional `BinArray`/`TickArray` fails certification.
- **Success criterion:** `0` stale certified overwrites; `100%` of read accounts certified.

### P0-2: Honor `SCAN_MAX_LOAN_SIZE_EVALUATIONS` & fix unproven analytical fast-path return (`RC-02`)
- **Affected:** `crates/arb-strategy/src/graph/tip_convergence.rs:101-235, 444`.
- **Current behavior:** Clamps fallback to `FAST_SIZING_FALLBACK_BUDGET=48` (`36` coarse points); accepts unproven partial-coverage edge (`continuous_model_maximum_proven == false`); ignores `price_impact_limit_bps` in analytical root; hardcodes `analytical_curve_segments: 0`.
- **Expected behavior:** Honor caller `max_candidates` budget (capped safely at `2_048`); fall back to bounded multi-peak search when `!sizing.continuous_model_maximum_proven` or when all 9 neighbors fail impact/feasibility; expose actual `analytical_curve_segments`.
- **Tests:** Regression test with concave/rising-edge curve proving fallback searches beyond `48` points and finds peak missed by `9`-point fast path.
- **Success criterion:** Reported `evaluation_budget` matches config; no unproven edge terminates search prematurely.

### P0-3: Pre-register canonical Fee Oracle keys on route discovery & separate fee floor from market sample (`RC-03`)
- **Affected:** `apps/bot/src/scanner/scan_multi/evaluation.rs:1201-1206`, `run/entry.rs:580-586, 2071-2079`, `pricing.rs:1106-1131, 2403-2530`.
- **Current behavior:** Active canonical key sets registered lazily inside `evaluate_candidate_inner` → `25/44` (56.8%) cold misses. `convert_cu_price_micro_lamports_with_cap` floors live samples ≤ `25,000` up to `25,000` while tagging `costs_complete = true`.
- **Expected behavior:** Derive and register canonical writable key sets from route discovery / startup reserve snapshots before dispatch (using bounded top-K ranked by route depth & tier). Explicitly record `priority_fee_floor_applied: bool` when a live sample is raised to `flat_cap`, and review whether `V1_PRIORITY_FALLBACK_LAMPORTS` should remain a floor on live samples or only a missing-sample fallback (human policy decision).
- **Tests:** Test asserting newly discovered route hits warm cache on first exact quote; test distinguishing live sample below floor vs missing sample.
- **Success criterion:** Cold fee misses drop from `56.8%` to `<15%`.

### P0-4: Fix high-severity DEX adapter bugs (`RC-07`)
- **Affected:**
  - `crates/arb-raydium/src/clmm_math/swap.rs:340-342` & `clmm.rs:1197-1201`: fail closed (or return actual `consumed_input`) when `remaining > 0` at `sqrt_price_limit_x64`.
  - `crates/arb-raydium/src/clmm_math/pool_state.rs:326-352` & `clmm.rs:155-163`: enforce `CLMM_AMM_CONFIG_DISC`, `trade_fee_rate < 1_000_000`, `protocol + fund <= 1_000_000`.
  - `crates/arb-raydium/src/cpmm.rs:229-236`: guard `trade_fee_rate + creator_fee_rate == 0` in `split_creator_fee`.
  - `crates/arb-raydium-amm-v4/src/lib.rs:202-227, 284-295, 297-335`: require `len == 165`, vault authority == `amm_authority`, not frozen, mint `len == 82`, and `nonce == canonical_bump` on quote path.
  - `crates/arb-pump/src/lib.rs:514-565, 956-976`: fix `ProtocolQuote.fee` double-count, fee-excluded `pump_price_impact_bps`, and fail-closed Token-2022 TLV parser (and decode `real_token_reserves` cap on BUY).
  - `crates/arb-meteora-dlmm/src/lib.rs:2784`: document/guard non-unique `output_transfer_fee` plateau.
- **Tests:** Targeted unit test for each bug before fixing (red → green).

---

## P1 — Discovery Starvation, Recovery Efficiency & Scheduler Correctness

### P1-1: Fix DFS route enumeration starvation (`RC-01`)
- **Affected:** `apps/bot/src/scanner/scan_multi/candidates.rs:166-539`, `crates/arb-strategy/src/graph/topology.rs:130-215`.
- **Current behavior:** `discover_cycles` exits at `two_hop_budget=308` on the first ~6–8 WSOL mint pairs (`9,258` pools → `265` routes, `2.9%` pools screened, `0–1` CPMM routes out of `594`).
- **Expected behavior:** Enumerate 2-hop cycles **per unordered mint pair** round-robin (weighted by pool depth & cross-DEX diversity) instead of raw DFS over WSOL adjacency; enumerate 3-hop cycles directly from pairs with ≥2 DEXs without burning budget re-finding 2-hop cycles.
- **Tests:** Synthetic 50-pair multi-DEX graph test proving every pair receives coverage before saturation (instead of first 6 pairs exhausting budget).
- **Success criterion:** Unique pools reaching `spot_screen` increases significantly beyond `270 / 9,258` with balanced DEX participation (DLMM, DAMM-V2, CLMM, CPMM).

### P1-2: Pre-screen pool tick/bin array initialization & fix recovery/negative cache bugs (`RC-05`)
- **Affected:** `evaluation.rs:849-896`, `recovery.rs:275-327, 550, 640-680`.
- **Current behavior:** `71/88` (80.7%) stale discards and `26/103` rejects hit missing PDAs; `evaluation.rs` discards `unique_new` from `try_acquire_recovery_permit`; `record_absence` uses pre-recovery slot and allows `observed_slot = None` to quarantine live accounts; `latest_valid_slots` is unbounded; `MissingAccountClass` collapses all variants to `MissingUnknownAccount`.
- **Expected behavior:** Use `unique_new` for recovery fetch; pass recovery response context slot (`min_context_slot` + `validate_rpc_snapshot_view_for_route`) into `record_absence`; reject unslotted absence when a live slot exists; bound `latest_valid_slots` with LRU/TTL; preserve specific `MissingBinArray`/`MissingTickArray` classes; quarantine pools whose initial arrays are confirmed uninitialized during discovery.
- **Success criterion:** `snapshot_missing_account` expired/rejected counts drop >60%.

### P1-3: Fix `QuoteScheduler` heap drift, WS penalty clear, hop-budget window & `requeue` leak (`RC-06`)
- **Affected:** `apps/bot/src/scanner/scan_multi/run/scheduler.rs:140-165, 455-465, 559-608, 711-760`, `run/entry.rs:2809`.
- **Expected behavior:** Use generation counter or lazy live-penalty lookup inside `pop_next` / re-heapify on penalty change; clear penalties on fresh WS account updates for the route's pools; switch 70/30 hop budget from lifetime cumulative to bounded sliding window & exclude expired/penalized 3-hop entries from `has_eligible_3hop`; decrement `state.served` and `dispatched_*` counters in `requeue`; fix `shard_slot_heads` shrink in `ws.rs:300-303` + `entry.rs:1902-1903`; fix single-account WS error tearing down full session (`data_feed.rs:1788-1884`).
- **Success criterion:** Penalized routes recover promptly on WS update; `never_dispatched` ratio drops; `requeue` leaves zero counter drift.

### P1-4: Plan Orca Whirlpool & PumpSwap AMM adapters (separate ADR, `RC-09`)
- Do **not** rush into Phase 10 patch without ADR and pinned upstream IDL/program sources. Include `PumpSwap v2` signed `i128 virtual_quote_reserves` accounting.

---

## P2 — Forensic Observability & Replay Quality

### P2-1: Fix `OpportunityRecorder` JSON keys & `opportunity_id` join (`RC-08`)
- **Affected:** `apps/bot/src/scanner/scan_multi/run/entry.rs:2832, 2896-2948, 3461, 3544, 3591-3606, 3637`.
- **Changes:**
  - Read `optimal_loan_amount_raw` (do NOT silently fall back to `loan_amount_raw` — keep both distinct!), `output_raw`, `max_price_impact_bps` / `route_price_impact_bps`, and `fee_snapshot.total_lamports`.
  - Keep a stable `dispatch_id` / `opportunity_id` (excluding mutable `snapshot_slot` from the join key; emit `snapshot_slot` as its own field) so `CandidateEnqueued → CandidateDispatched → ExactQuoteCompleted` join at **100%**.
  - Emit `OpportunityExpired` / `Stale` on `PopOutcome::Expired`/`Obsolete`, preserve original task revision in `sweep_expired`, populate `token_path` and `fee_source`/`fee_sample_age_ms`.
  - Enforce reporting invariant: never compare `best_gross` from one candidate/run against `best_net` from another candidate/run as if they were one trade.

---

## Phase 10 Validation Protocol (After Approval Only)

1. Run targeted unit tests for each P0/P1/P2 fix (`red → green`).
2. Run: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --quiet`, `cargo build --release -p bot --bin scan_multi`.
3. Run 3 comparable Mainnet Shadow windows (`runA-curated`, `runB-targeted`, `runC-targeted`), each `120s watch + 45s drain`, keeping `APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `SCAN_SIMULATE=0`, `MAX_SLOT_SKEW=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta`.
4. Compare Phase 20 vs Phase 19 across pool screening coverage, fee-complete %, cold misses, `snapshot_missing_account`, `never_dispatched`, `opportunity_id` join rate, and gross/net distribution.
