# SOLANA-HFT — Phase 20: Real Execution Call Graph

**Date:** 2026-12-31
**Machine-readable artifacts:** [`execution_call_graph.json`](../../artifacts/phase20-reverse-engineering-20261231/execution_call_graph.json), [`function_inventory.json`](../../artifacts/phase20-reverse-engineering-20261231/function_inventory.json) (`1,699` functions), [`function_dependency_graph.json`](../../artifacts/phase20-reverse-engineering-20261231/function_dependency_graph.json) (`2,705` edges).

---

## Stage A — Application Startup

| Function | File | Callers | Inputs | Outputs | Side Effects | Errors | Next Function | Evidence |
|---|---|---|---|---|---|---|---|---|
| `main` | `apps/bot/src/bin/scan_multi.rs` | OS | CLI `--watch`, `--watch-seconds`, subcommand | exit code | Mutates `SCAN_WATCH_SECONDS` env var | Prints stderr, `exit(1)` | `scanner::run` | `scan_multi.rs:30-48` |
| `run` | `apps/bot/src/scanner/scan_multi/run/entry.rs` | `main` | `.env`, env vars, `Config` | `Result<()>` | Loads config, RPC warmup, spawns WS/workers, writes JSON/JSONL | Propagates config/RPC/discovery errors | Orchestrates Stages B–F | `entry.rs:15-5253` |
| `load_targeted_inventory` / `discover_mainnet_inventory` | `apps/bot/src/scanner/scan_multi/discovery.rs` | `run` | `cluster`, `SCAN_INVENTORY_MODE` | `(pools, reserves, DiscoveryFunnel)` | Reads local JSON (P18/19: 10,664 pools, 5 DEXs) or RPC `gPA` | File/cluster/RPC errors | `select_active_kamino_reserves` | `entry.rs:224-243` |
| `select_active_kamino_reserves` | `apps/bot/src/scanner/scan_multi/kamino.rs` | `run` | `rpc_urls`, `reserves`, `flash_source` | `(best_reserve, kamino_flash_fee_sf)` | Fetches & filters Kamino reserves (10 → 8 active WSOL) | Stale/invalid reserve reject | `filter_pools_by_hygiene` | `entry.rs:305-306` |
| `filter_pools_by_hygiene` | `apps/bot/src/scanner/scan_multi/discovery.rs` | `run` | `pools`, `&mut best_reserve`, `rpc_urls`, `risk_config` | `(filtered_pools, MintHygieneSummary)` | Checks 7,899 mints, drops 1,406 pools → 9,258 | RPC/mint decode errors | `curated_pair_pools` / `select_route_universe` | `entry.rs:315-316` |
| `start_quote_workers` | `apps/bot/src/scanner/scan_multi/run/quote_workers.rs` | `run` | `worker_count` (4), queue cap, adapters, shared revisions | `QuoteWorkerPool` | Spawns 4 worker threads with bounded `jobs`/`results` channels | Channel send/panic catch | `connect_ws_shard` | `entry.rs:714`, `quote_workers.rs:144-290` |

---

## Stage B — Market Discovery, Pool Universe & Candidate Generation

```text
load_targeted_inventory (10,664 pools: 5,006 DLMM, 3,000 DAMM-V2, 2,000 CLMM, 656 CPMM, 2 AMMv4; 0 Pump/Orca)
  → filter_pools_by_hygiene (9,258 pools kept; 1,406 dropped)
  → curated_pair_pools (runA: 140) / select_route_universe (runB/C: 9,258)
  → build_global_candidates (candidates.rs:166-539)
      → filter_pareto_reserves_per_mint (candidates.rs:573-616): 8 WSOL reserves → 1 Pareto reserve
      → SCAN_MAX_POOLS_PER_PAIR=8 cap
      → RouteGraph::discover_cycles (topology.rs:130-215): two_hop_budget=308, tier3_fetch_budget=512
          [BOTTLENECK: DFS exits at first ~6-8 WSOL pairs -> 265 routes from 270/9,258 pools (limit_reached=true)]
      → two_leg_candidate_identity (dedupes A->B / B->A)
      → SCAN_MAX_ROUTES_PER_PAIR=16 cap
  → prioritize_candidates_with_reserves (candidates.rs:645-738)
  → PoolSpotTable::hydrate_and_screen_with_rejected (entry.rs:556-568, spot_filter.rs:942-1075)
      [runA: 88 -> 44 | runB: 265 -> 143 | runC: 265 -> 134]
```

**DexAdapter wiring in `entry.rs:169-215`:** `MeteoraDlmmAdapter`, `DammV2Adapter`, `RaydiumCpmmAdapter`, `RaydiumClmmAdapter`, `PumpFunAdapter`, `DammV1Adapter`, `DlmmProAdapter`, `AmmV4Adapter`, `StableAdapter`. *(No Orca Whirlpool, no PumpSwap AMM.)*

---

## Stage C — Market Data & WebSocket Lifecycle

| State Transition | Function | File & Lines | Notes |
|---|---|---|---|
| Connect + initial `slotSubscribe` | `connect_ws_shard` → `connect_with_capacity_and_commitment` | `ws.rs:27-46`, `data_feed.rs:730-818` | Ready returned with 0 account subs; queue cap `16,384` |
| Pending → Confirmed (ACK) | `record_pending` → `record_confirmed` | `data_feed.rs:340-361` | Local `session_binding_id`; clears `self.reconnecting=false` prematurely |
| Confirmed → Healthy (1st payload) | `note_notification_with_slot` | `data_feed.rs:375-388` | Separate from ACK; `observed_ws_account_keys.insert` (`entry.rs:2089-2093`) |
| Confirmed → Stalled | `feed_state` check (`>15s` no slot heartbeat/payload) | `data_feed.rs:425-451` | Static account stays Confirmed/Healthy if slot heartbeats live |
| Account update → Store | `AccountStore::apply` → `apply_locked` | `arb-state/src/lib.rs:278-334` | Local monotonic `write_version`; `received_at_ns` precedes `write_version` |
| Reconnect / teardown | `reset_to_pending` | `data_feed.rs:398-409` | Single-account non-session error tears down entire session (`1788-1884`) |
| Unsubscribe / shard drop | `try_unsubscribe_ws_account_key` | `ws.rs:264-306` | Drops empty secondary shard without shrinking `shard_slot_heads` in `entry.rs` |

**Warmup gap:** `AccountStore` starts empty (no HTTP `replace_all` warmup into store). `bundle_live_with_static` (`lib.rs:874-1015`) guards un-warmed routes by requiring every dynamic key + Clock sysvar to be WS-observed, falling back to `fetch_validated_snapshot_view`.

---

## Stage D — Scheduler Dispatch & Worker Harvest

```text
WS update / rescan
  → mark_routes_dirty (entry.rs)
  → QuoteScheduler::enqueue (entry.rs:3438, scheduler.rs:341-423)
      Per-(family, market) heap key: (tier, failure_penalty, Reverse(rank_bucket), seq) [scheduler.rs:140-165]
      Emits CandidateEnqueued (opportunity_id with snapshot_slot=None) [entry.rs:3461-3471]
  → QuoteScheduler::sweep_expired (entry.rs:3525, scheduler.rs:470-489)
      Emits OpportunityExpired (current revision, snapshot_slot=None) [entry.rs:3544-3554]
  → QuoteScheduler::pop_next (entry.rs:3588, scheduler.rs:528-710)
      DispatchScore: (hop_budget_penalty + monopoly_excess, effective_tier, failure_penalty, Reverse(rank_bucket), ...)
      Default 70/30 2-hop/3-hop lifetime cumulative budget
  → QuoteWorkerPool::try_submit (entry.rs:3617, quote_workers.rs:86-95)
      Emits CandidateDispatched (snapshot_slot=None) [entry.rs:3637-3647]
  → Harvest loop (entry.rs:2701-3063)
      → quote_result_freshness_with_certification (quote_workers.rs:465-490)
          [BUG: accepts stale CertifiedImmutableSnapshot without slot > latest_update_slot check]
      → note_route_failure_penalty / clear_route_failure_penalty (entry.rs:2788-2812)
      → Emits ExactQuoteCompleted (snapshot_slot=Some(slot)) -> 0/44 opportunity_id join!
```

---

## Stage E — Snapshot Capture, Certification, Fee Oracle, Sizing & Profit Evaluation

```text
evaluate_candidate (evaluation.rs:277)
  → evaluate_candidate_with_provenance (evaluation.rs:301)
  → evaluate_candidate_inner (evaluation.rs:631-1705)
      1. Collect base_keys + refined_all + refined_flash + CLOCK_SYSVAR_ID (640-795)
      2. If missing key: try_acquire_recovery_permit (recovery.rs:275) [discards unique_new!] -> fetch_snapshot_view (no min_context_slot) -> record_absence (uses pre-recovery slot!)
      3. certify_snapshot (immutable_snapshot.rs:601) + certify_snapshot_before_quote (integrity.rs:745) [MAX_SLOT_SKEW=0; omits optional keys; require_healthy_subscription=false, require_known_integrity=false]
      4. canonical_fee_writable_keys -> register_active_route_fee_keys (evaluation.rs:1201-1206) [LAZY: 1st quote always cold]
      5. external_costs (pricing.rs:2650-2760) -> priority_fee_quote -> convert_cu_price_micro_lamports_with_cap (pricing.rs:1106-1131) [25k floor]
      6. converge_multi_hop_tip_with_sizing_scored_and_impact_limit (tip_convergence.rs:400-455)
          → optimize_multi_hop_loan_amount_fast_scored_with_impact_limit (tip_convergence.rs:64-235)
              → optimize_analytical_route_best_effort (9 neighbors; accepts unproven edge)
              → fallback clamped to FAST_SIZING_FALLBACK_BUDGET=48 (36 coarse pts)
              → check_price_impact_bps (risk.rs:510-536, limit=50 bps in .env)
      7. Conditional sync fee refresh if gross>0 & incomplete (evaluation.rs:1352-1378)
      8. Final classification & JSON emission (evaluation.rs:1431-1895)
          [keys emitted: optimal_loan_amount_raw, output_raw, max_price_impact_bps, fee_snapshot.total_lamports]
```
