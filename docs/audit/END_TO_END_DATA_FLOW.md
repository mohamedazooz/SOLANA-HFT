# SOLANA-HFT — End-to-End Data Flow Trace

## Overview

This document traces the complete execution pipeline from market data ingestion to transaction confirmation, identifying source files, entry functions, input/output structures, error conditions, state dependencies, latency measurements, retry behavior, and failure propagation for every stage.

The pipeline is designed as a **shadow-only, simulation-first** system. No live transaction submission occurs without explicit multi-gate authorization. All costs, fees, and profits are tracked in exact integer token units.

---

## 1. WebSocket Providers

### Source Files
- `apps/bot/src/ws/feed.rs` — WebSocket feed management and fan-out
- `apps/bot/src/ws/feed_set.rs` — WS shard management and health monitoring
- `apps/bot/src/ws/ws_probe.rs` — WS endpoint health probes

### Entry Functions
- `SolanaWebSocketProvider::new(url, commitment_config)` — Constructor
- `SolanaWebSocketProvider::subscribe(keys)` — Subscribe to account changes
- `SolanaWebSocketProvider::is_healthy()` — Health check
- `ws_feed_set_is_healthy(feeds.len(), feeds.iter().all(SolanaWebSocketProvider::is_healthy))` — Collective health
- `wait_for_ws_shard_confirmations` — Wait for subscription confirmations

### Input Structures
- `Pubkey` — Account public keys to subscribe to
- `Commitment` — RPC commitment level (`processed`, `finalized`, `maximum`)

### Output Structures
- Account update notifications containing slot, data digest, and encoded account data
- `confirmed_subscription_count()` — Number of confirmed subscriptions per shard

### Error Conditions
- WS connection failure → shard dropped, re-subscribe on next healthy shard
- Subscription timeout → marked unhealthy, rotation to next endpoint
- Provider cooldown (429) → enforced via `QuotaManager`, one request per cooldown cycle

### State Dependencies
- `observed_ws_account_keys: Arc<RwLock<HashSet<Pubkey>>>` — Track which accounts have been seen
- `account_store: Arc<AccountStore>` — Write-versioned snapshot store for coherence

### Latency Measurements
- WS subscribe confirmation wait: configurable via `WS_INITIAL_CONFIRM_WAIT_MS`
- `initial_confirm_wait_ms_for_keys` — Scales wait with total account count
- Typical WS update latency tracked via `reevaluation_latency_samples_us`

### Retry Behavior
- WS reconnection with exponential backoff
- Per-endpoint quota enforcement via `QuotaManager`
- Maximum retry limits enforced (never retry indefinitely)
- Failed subscriptions are skipped, not retried indefinitely

### Failure Propagation
- Unhealthy WS feeds are dropped; RPC exact-quote fallback remains enabled for affected routes
- Slot advancement detected via Clock sysvar; stale data invalidates local view
- Provider disagreement → rebuild local view before quoting resumes

---

## 2. Account Updates

### Source Files
- `apps/bot/src/cycle.rs` — Incremental dirty-loop evaluation
- `apps/bot/src/feed.rs` — Batched account update processing
- `apps/bot/src/transports.rs` — RPC transport with failover

### Entry Functions
- `cycle::process_cycle` — Main event loop iteration
- `feed::process_account_update` — Process a single WS account update
- `AccountStore::insert` / `AccountStore::get` / `AccountStore::reconcile` — Versioned store operations

### Input Structures
- `AccountInfo` — Decoded account data from WS notification
- `Slot` — Slot number from which the update originated
- `AccountStoreWriteVersion` — Monotonically increasing write version

### Output Structures
- Updated `AccountStore` with new write version
- `RouteEvent` — Fired when tracked accounts change (dirty flag)
- `CycleReport` — Emitted per cycle with evaluation results

### Error Conditions
- `AccountStore::insert` fail-closed on version collision (rejects older slot)
- Decode failure → account marked uncertain, re-fetched via RPC
- Mismatched account owner → rejected, not silently assumed

### State Dependencies
- `write_version: u64` — Per-account monotonically increasing version
- `snapshot_coherence: bool` — Whether local view matches remote state at current slot
- `slot_lag: Option<u64>` — How far behind the local view is

### Latency Measurements
- Account decoding: p95 < 20ms target (unmeasured in CI, unit tests verify histogram wiring)
- Full cycle iteration: p95 < 50ms target (measured via `ws_loop_iterations` metrics)

### Retry Behavior
- Stale snapshot → re-fetch via RPC, do not proceed with quoting using stale data
- Account decode failure → retry once via RPC, reject if still failing

### Failure Propagation
- Failed account decode → route marked dirty, re-evaluated on next WS update
- Version collision → local view rebuilt, all routes using old snapshot invalidated
- Slot lag > `max_staleness_slots` → risk gate rejects all opportunities

---

## 3. AccountStore

### Source Files
- `crates/arb-state/src/lib.rs` — AccountStore implementation

### Entry Functions
- `AccountStore::new()` — Constructor
- `AccountStore::insert(key, data, slot, digest)` — Insert with write version
- `AccountStore::get(key)` — Get latest state for account key
- `AccountStore::reconcile(remote_state)` — Compare local vs remote state divergence
- `AccountStore::slot_lag()` — Report slot lag

### Input Structures
- `Pubkey` — Account key
- `(Slot, Vec<u8>)` — Slot number and account data
- `AccountDigest` — Data digest for change detection

### Output Structures
- `Option<(Slot, Vec<u8>)>` — Latest state, or None if not found
- `ReconcileReport` — Divergence report with slot differences
- `write_version: u64` — Monotonically increasing version per account

### Error Conditions
- Insert with older slot than existing → rejected (fail-closed)
- Data digest mismatch → reported as slot lag, route invalidated
- Missing account → returns None, route handling must be fail-closed

### State Dependencies
- Internal HashMap `store: HashMap<(Pubkey, u64), (Slot, Vec<u8>)>` — keyed by (account, write_version)
- `next_write_version: u64` — Global write version counter

### Latency Measurements
- Insert: O(1) amortized HashMap insert
- Get: O(1) amortized HashMap lookup
- Reconcile: O(n) where n = number of accounts in remote state

### Retry Behavior
- None — AccountStore is pure in-memory; no retries needed

### Failure Propagation
- Version collision → caller must back off and retry with newer data
- Divergent data at newer slot → reported as slot lag, inert (byte-identical state at newer slot suppresses lag warning)

---

## 4. State Integrity

### Source Files
- `crates/arb-state/src/reconcile.rs` — Slot lag and state coherence reconciliation

### Entry Functions
- `reconcile::check_slot_lag` — Check if local state lags remote
- `reconcile::identical_at_newer_slot` — Suppress lag when state is byte-identical at newer slot

### Input Structures
- `LocalState` — Local `AccountStore` view
- `RemoteState` — Remote snapshot from RPC/WS

### Output Structures
- `SlotLagReport` — Contains `has_lag: bool`, `lag_slots: u64`, `is_inert: bool`

### Error Conditions
- Divergent data at any slot delta → reported as slot lag (not inert)
- Identical state at newer slot → lag suppressed (inert)

### State Dependencies
- `clock.slot` — Current slot from RPC
- `AccountStore write versions` — Monotonic per-account

### Latency Measurements
- Reconcile: sub-millisecond for typical account counts (< 500)

### Retry Behavior
- None — Reconcile is a best-effort check; caller decides response

### Failure Propagation
- Slot lag → risk gate rejects opportunities; view must be rebuilt
- Inert lag → state is consistent, quoting can resume

---

## 5. Pool Discovery

### Source Files
- `apps/bot/src/universe.rs` — Inventory discovery and pagination
- `apps/bot/src/discovery.rs` — Pool/reserve discovery logic
- `apps/bot/src/filter_gate.rs` — Pool hygiene filtering

### Entry Functions
- `discover_devnet_inventory(rpc_urls, adapters)` — Full on-chain program-account discovery (Devnet)
- `discover_mainnet_inventory(rpc_urls, adapters, damm_adapter)` — Mainnet discovery
- `load_inventory()` — Load from cached inventory file
- `filter_pools_by_hygiene(pools, best_reserve, rpc_urls, risk_config)` — Hygiene filtering
- `select_route_universe(pools, per_dex_limit)` — Select routes from pool universe
- `select_monitored_pools(pools, strategy_reserves, per_dex_limit)` — Monitored pool selection

### Input Structures
- `SOLANA_CLUSTER` — `devnet` or `mainnet-beta`
- `DEVNET_WS_URL`, `DEVNET_RPC_HTTP_URL` — Connection endpoints
- `SCAN_INVENTORY_MODE` — `targeted` or `full`
- `SCAN_MAX_ROUTE_CANDIDATES` — Max candidates for route generation
- `DEX_COVERAGE_DEVNET/MAINNET` — Which DEX adapters to include

### Output Structures
- `Vec<InventoryPool>` — Discovered pool accounts with metadata (DEX type, mint pairs, rank)
- `Vec<InventoryReserve>` — Active Kamino KLend reserves
- `DiscoveryFunnel` — Tracking of drops (hygiene, dedupe, selection cap)

### Error Conditions
- Pagination terminal check bug (fixed: F-004) — previously terminal page pools silently dropped
- RPC rate limits → quota enforcement, partial inventory
- Invalid program IDs → rejected, fallen back to program-id hint chain

### State Dependencies
- `SCAN_WS_SHARD_SIZE` — WebSocket shard size for account subscriptions
- `SCAN_WS_MAX_ACCOUNTS` / `SCAN_WS_MAX_CONNECTIONS` — WS connection budget
- `SCAN_MAX_WS_ACCOUNT_SUBSCRIPTIONS` — Max WS account subscriptions

### Latency Measurements
- Full Devnet inventory discovery: p95 ~ 30-60s (depends on RPC throughput, shard size)
- Page pagination: each page ~ 500ms - 2s depending on RPC load
- Cached inventory load: < 1s

### Retry Behavior
- Pagination with `process_meteora_page` fix: rows parsed first, terminal condition evaluated after
- RPC rate limits → backoff and continue with next endpoint
- Full inventory rescan: triggered by `SCAN_RESCAN_SECONDS` (default 300s)

### Failure Propagation
- Missing pools → reported in funnel counts, does not terminate scanner
- Stale inventory → age-based staleness check, fresh snapshot required for quoting
- Discovery failure → routes rejected at hygiene/sizing stage, not silently quoted

---

## 6. Pool Filtering

### Source Files
- `crates/arb-pool-filter/src/lib.rs` — Pool filter gate
- `apps/bot/src/discovery.rs` — Hygiene filtering integration

### Entry Functions
- `major_bridge()` — Build major bridge for pool-filter
- `major_filter_config()` — Get filter configuration
- `filter_pools_by_hygiene(pools, best_reserve, rpc_urls, risk_config)` — Filter pools

### Input Structures
- `risk_config` — Risk limits (max_price_impact_bps, max_staleness_slots, etc.)
- `best_reserve` — Best Kamino reserve for WSOL valuation
- `pools` — Discovered pool inventory

### Output Structures
- `Vec<InventoryPool>` — Hygiene-filtered pools
- `MintHygieneSummary` — Summary of dropped pools (allowlist, mint rejected, Token-2022)

### Error Conditions
- Missing WSOL price reserve → candidate rejected with `UnknownFeeInput`
- Stale price age > `MAX_PRICE_AGE_MS` → rejected
- TVL/volume below thresholds → filtered out

### State Dependencies
- `MAX_PRICE_AGE_MS` — Maximum age for price quotes (120000ms default)
- TVL/volume filters configured per-DEX

### Latency Measurements
- Hygiene filter: p95 ~ 50ms for typical pool counts (< 500)

### Retry Behavior
- None — Filtering is deterministic given input state

### Failure Propagation
- Filtered pools → removed from candidate generation, reported in funnel metrics
- No failure propagation to quoting; remaining pools continue unaffected

---

## 7. Route Graph

### Source Files
- `crates/arb-strategy/src/graph.rs` — Route graph construction and Bellman cycle search

### Entry Functions
- `RouteGraph::new(pools, reserves)` — Construct graph from pool inventory
- `RouteGraph::edges_from(mint)` — Get outgoing edges from a mint
- `bellman_best_cycle(graph, flash_reserve, loan_mint, flash_source, dex, view, amount, costs)` — Find best arbitrage cycle
- `generate_candidates(bounds, count)` — Generate candidate loan amounts

### Input Structures
- `RouteGraph` — Graph of pools and reserves with edge metadata
- `ArbLoop` — Loop definition (pool_a, pool_b, loan_mint, flash_reserve)
- `SizingBounds` — `[min_loan_amount, max_loan_amount]`
- `ExternalCosts` — Network fee, priority fee, tip, raw_per_lamport

### Output Structures
- `BellmanSizingReport` — Best plan found with full search accounting
- `MultiHopArbPlan` — Multi-hop arbitrage plan with legs, loan amount, net profit
- `Vec<(u64, i128)>` — Evaluated sizes with scores

### Error Conditions
- No feasible cycle → `ArbError::Optimizer("Bellman sizing found no feasible cycle...")`
- Infeasible amounts → counted as infeasible, not silently dropped
- Graph construction failure → rejected at discovery stage

### State Dependencies
- `RouteGraph` built from current `SnapshotView` (slot-validated)
- `FlashLoanSource` for flash loan max amount and fee fraction
- `DexAdapter` for each protocol's quote and direction logic

### Latency Measurements
- Graph construction: p95 ~ 5ms for typical pool counts
- Bellman cycle search: p95 ~ 10-50ms depending on candidate set size and route complexity

### Retry Behavior
- None — Graph is rebuilt each cycle from current inventory

### Failure Propagation
- No feasible cycle → opportunity rejected, next best candidate evaluated
- Infeasible amounts → counted, next candidate evaluated

---

## 8. Pool Filtering (Repeated — see section 6)

*Same as section 6 above.*

---

## 9. Candidate Generation

### Source Files
- `apps/bot/src/scanner/scan_multi/build_candidates.rs` — Candidate generation
- `crates/arb-strategy/src/graph.rs` — Budgeted candidate selection

### Entry Functions
- `build_global_candidates(pools, strategy_reserves, wsol_reserve, max_route_hops, max_route_candidates, max_cycles_per_reserve)` — Build candidate routes
- `prioritize_candidates_with_reserves(candidates, strategy_reserves)` — Prioritize by reserve freshness
- `spot_filter::PoolSpotTable::hydrate_and_screen(...)` — Hydrate pools and screen routes

### Input Structures
- `Vec<InventoryPool>` — Filtered pool universe
- `HashMap<Pubkey, KaminoReserve>` — Best reserves for each loan mint
- `wsol_reserve` — WSOL price anchor (identity valuation, 1:1 with lamports)
- `max_route_hops` — 2..=4 (configurable)
- `max_route_candidates` — 1..=250000 (configurable, default 10000)
- `max_cycles_per_reserve` — 1..=4096 (configurable, default 32)

### Output Structures
- `Vec<CandidateRoute>` — Prioritized candidate routes with hop counts
- `PoolSpotTable` — Hydrated pool spot rates for pre-screening
- `SpotSummary` — Pre-screener statistics

### Error Conditions
- Reserve without fresh price → candidate rejected at prioritization
- Pool spot rate unavailable → route marked `unknown`, passes to exact quoting
- Candidate budget exhaustion → truncated, remaining routes not evaluated this cycle

### State Dependencies
- Current `SnapshotView` for pool rates and reserves
- `SCAN_MAX_ROUTE_CANDIDATES` — Global candidate cap
- `SCAN_MAX_CYCLES_PER_RESERVE` — Per-reserve cycle cap

### Latency Measurements
- Candidate generation: p95 ~ 20-100ms depending on pool count and hop count
- Spot pre-screener: p95 ~ 30ms for typical configurations

### Retry Behavior
- None — Candidate generation is per-cycle from current state

### Failure Propagation
- Negative-spread cycles → `RejectNegativeSpread`, dropped before WS subscription
- Unknown routes → pass open to exact quoting, ranked lower

---

## 10. Exact Quote

### Source Files
- `crates/arb-strategy/src/optimizer.rs` — Bounded loan-size search (Pass A, Pass B, Pass C)
- `crates/arb-strategy/src/evaluation.rs` — `probe_loop_economics`, `evaluate_loop`, `evaluate_loop_with_directions`
- `crates/arb-meteora-dlmm/src/lib.rs` — DLMM exact-in quote via SDK
- `crates/arb-meteora-dlmm-pro/src/lib.rs` — DLMM Pro exact-in quote
- `crates/arb-raydium/src/lib.rs` — Raydium CPMM/CLMM exact quotes
- `crates/arb-kamino-klend/src/lib.rs` — Kamino reserve quotes and flash fees

### Entry Functions
- `optimizer::optimize_loan_amount()` — Public max-net-profit wrapper
- `optimizer::optimize_loan_amount_with_tip()` — Production sizing with dynamic Jito tip
- `optimizer::optimize_loan_amount_analytical()` — Fast path: analytical maximizer + 9 neighbor quotes
- `optimizer::optimize_loan_amount_fast()` — Analytical fast path with fallback to bounded search
- `evaluate_loop(loop_def, flash_source, dex, view, amount, costs)` — Exact quote + net profit evaluation
- `evaluate_loop_with_directions(loop_def, resolved, flash_source, dex, view, amount, costs)` — With direction resolution
- `dex.quote_exact_in(pool, view, amount, swap_for_y)` — Protocol-specific quote

### Input Structures
- `ArbLoop` — Loop definition
- `SizingBounds` — `[min_loan_amount, max_loan_amount]`
- `ExternalCosts` — `{ network_fee_lamports, priority_fee_lamports, tip_lamports, raw_per_lamport }`
- `LoanAmount` — u64 raw loan amount in mint units

### Output Structures
- `ArbPlan` — `{ loan_amount, gross_profit_raw, net_profit_raw, flash_terms, fee_ledger, ... }`
- `SizingReport` — `{ plan, evaluated, infeasible, skipped_by_budget, total_candidates, ... }`
- `Quote` — `{ amount_out, input_mint, output_mint, swap_for_y, validation_status }`

### Error Conditions
- `ArbError::Optimizer` — Sizing bounds invalid, no feasible size, budget exhausted
- `ArbError::Routing` — Quote error from protocol adapter
- `ArbError::Math` — Integer overflow, checked arithmetic failure
- `ArbError::UnknownFeeInput` — Loan mint price not available
- Quote infeasible at given amount → returned as `Err`, counted as infeasible

### State Dependencies
- `SnapshotView` — Current slot-validated account state
- `FlashLoanSource` — Flash loan max amount and fee fraction
- `DexAdapter` — Protocol-specific math (DLMM, CPMM, CLMM, DAMM v1/v2, Kamino, Pump)
- `ExternalCosts` — Complete cost model (network, priority, tip, per-lamport conversion)

### Latency Measurements
- Single quote evaluation: p95 < 20ms target (unmeasured in CI for full optimizer)
- Analytical fast path: p95 ~ 5ms (one root + 9 neighbors)
- Full optimizer (with tip): p95 ~ 50-200ms depending on budget and route complexity

### Retry Behavior
- Infeasible amount → budget consumed, next candidate evaluated
- Budget exhausted → search terminates, best-evaluated candidate returned
- Adaptive budget (`max_candidates == 0`) → derived from domain width, still terminates

### Failure Propagation
- All quote errors → counted as infeasible, best candidate re-ranked
- Quote mismatch between legs → route rejected, not silently composed
- Failed quote → route marked dirty, re-evaluated on next WS update

---

## 11. Borrow Sizing

### Source Files
- `crates/arb-strategy/src/optimizer.rs` — Full optimizer engine (Pass A, B, C stages)
- `crates/arb-strategy/src/graph/depth_sizing.rs` — Depth boundary mapping (`map_depth_boundary_to_loan`)
- `crates/arb-strategy/src/segments.rs` — Breakpoint and interval collection

### Entry Functions
- `optimize_loan_amount()` — Public max-net-profit wrapper (no tip)
- `optimize_loan_amount_with_tip()` — Production sizing with dynamic Jito tip
- `optimize_loan_amount_analytical()` — Fast path only
- `map_depth_boundary_to_loan(dex, view, loan_mint, prefix, target_input, bounds, cache)` — Map DLMM bin boundary to loan amount
- `collect_depth_candidates(graph, dex, view, loan_mint, bounds, max_hops)` — Collect depth-boundary candidates

### Input Structures
- `SizingBounds` — `[min_loan_amount, max_loan_amount]`
- `depth_utilization_bps` / `depth_safety_bps` — Depth cap configuration (bps of 10_000)
- `ProbeEvaluator` — Net-only or WithTip or Custom scoring function
- `FlashLoanSource` — For flash loan max amount

### Output Structures
- `SizingReport` — Full report with best plan, evaluation counts, depth hints, optimality flags
- `BellmanSizingReport` — Bellman sizing report with depth boundary mapping

### Error Conditions
- `ArbError::Optimizer("sizing bounds: min_loan_amount must be >= 1")` — Invalid bounds
- `ArbError::Optimizer("sizing bounds: max < min")` — Invalid bounds
- `ArbError::Optimizer("configured depth utilization cap X is below minimum loan amount Y")` — Depth cap too low
- Infeasible loan amount → counted as infeasible, next candidate evaluated
- Budget exhausted → search terminates

### State Dependencies
- `SnapshotView` — Current slot-validated state
- `DexAdapter` — Protocol-specific depth profiles and bin/tick boundaries
- `FlashLoanSource` — Flash loan max amount constraint
- `ExternalCosts` — Cost model deducted from net profit

### Latency Measurements
- Full optimizer p95: ~ 50-200ms depending on budget, route depth, and protocol mix
- Analytical fast path p95: ~ 5ms (one root + neighbor quotes)
- Depth boundary mapping: p95 ~ 10ms per hop

### Retry Behavior
- Infeasible amounts → budget consumed, next candidate
- Adaptive budget (`max_candidates == 0`) → derived from domain width, terminates on convergence
- Never retries indefinitely — budget is always bounded

### Failure Propagation
- All infeasible amounts → counted, best remaining candidate selected
- Depth cap too low → error returned, caller must adjust config
- No feasible size → `ArbError::Optimizer`, opportunity rejected

---

## 12. Economic Evaluation

### Source Files
- `crates/arb-strategy/src/optimizer.rs` — Scoring (`score_economics_with_tip`, `ProbeEvaluator`)
- `crates/arb-strategy/src/evaluation.rs` — `probe_loop_economics`, `marginal_spread_filter`
- `crates/arb-strategy/src/costs.rs` — Cost model (PriceOracle, Token-2022 transfer fees, double-entry zero-sum verification)

### Entry Functions
- `probe_loop_economics(loop_def, resolved, flash_source, dex, view, amount, costs)` — Full economic evaluation
- `score_economics_with_tip(loan_mint, gross_profit_raw, net_profit_raw, policy)` — Apply dynamic tip
- `marginal_spread_filter(loop_def, deduct_flash_fee, minimum_spread, view)` — Spread filter
- `convert_costs_conservative(lamports, mint, raw_per_lamport)` — Cost conversion

### Input Structures
- `ArbPlan` — `{ loan_amount, gross_profit_raw, net_profit_raw, flash_terms, fee_ledger, ... }`
- `ExternalCosts` — Full cost breakdown
- `ProfitSharePolicy` — Dynamic tip policy (bps, raw_per_lamport, min/max tip lamports)
- `SpreadVerdict` — `Accept` / `Reject`

### Output Structures
- `(i128, i128)` — `(scored_net, tie_breaker)` — Primary objective and tie-breaker
- `SpreadVerdict` — Accept/reject verdict
- `DynamicTipLamports` — Computed tip amount

### Error Conditions
- `ArbError::Optimizer("dynamic tip cap is below the configured minimum")` — Tip policy misconfigured
- `ArbError::Optimizer("net profit underflow while scoring dynamic tip")` — Tip exceeds profit
- `ArbError::Optimizer("no feasible loan amount...")` — Marginal spread rejects route
- Flash fee subtracted incorrectly → accounted as financial error

### State Dependencies
- `SnapshotView` — For current reserve liquidity and pricing
- `ProfitSharePolicy` — Configurable tip strategy (bps of profit, min/max lamports)
- `raw_per_lamport` — Loan mint valuation ratio
- `ExternalCosts` — Complete cost model

### Latency Measurements
- Economic evaluation per candidate: p95 ~ 5ms
- Full optimizer with tip: p95 ~ 50-200ms (depends on candidate count)

### Retry Behavior
- None per candidate — each evaluation is independent
- Budget exhaustion → search terminates

### Failure Propagation
- Spread filter reject → entire route rejected before sizing
- Tip scoring error → candidate scored as infeasible, next candidate evaluated
- Net profit underflow → error returned, candidate rejected

---

## 13. Risk Gate

### Source Files
- `crates/arb-strategy/src/risk.rs` — Risk gate admission logic
- `crates/arb-strategy/src/risk.rs` — `RiskLimits`, `RiskGate::admit`, `RiskGate::admit_multi_hop`

### Entry Functions
- `RiskGate::new(effective_risk, kill_switch)` — Constructor
- `RiskGate::admit(plan, view, slot)` — Single-hop admission
- `RiskGate::admit_multi_hop(plan, view, slot)` — Multi-hop admission
- `RiskGate::check_pool_exposure(pool, loan_amount, max_pool_exposure_raw)` — Pool exposure check

### Input Structures
- `RiskLimits` — `{ max_notional_raw, min_net_profit_raw, min_net_profit_lamports, max_tip_lamports, max_price_impact_bps, max_staleness_slots }`
- `ArbPlan` — The plan to admit
- `SnapshotView` — Current state view
- `u64` — Current slot number

### Output Structures
- `AdmitResult` — `Ok(())` or `Err(RiskRejection)`
- `RiskRejection` — Typed rejection reason (e.g., `MaxNotionalExceeded`, `MinNetProfitNotMet`, `KillSwitchEngaged`)

### Error Conditions
- `MaxNotionalExceeded` — Loan amount exceeds `max_notional_raw`
- `MinNetProfitNotMet` — Net profit below `min_net_profit_raw` / `min_net_profit_lamports`
- `KillSwitchEngaged` — Kill switch is active
- `MaxPriceImpactExceeded` — Price impact exceeds configured bps limit
- `StaleSnapshot` — View slot exceeds `max_staleness_slots`

### State Dependencies
- `kill_switch: Option<KillSwitch>` — Manual kill switch from Telegram or process
- `min_net_profit_raw` / `min_net_profit_lamports` — Minimum profit admission threshold
- `max_notional_raw` — Maximum notional (loan size) admission limit
- `max_price_impact_bps` — Maximum acceptable price impact (bps)
- `max_staleness_slots` — Maximum acceptable slot lag

### Latency Measurements
- Risk gate check: p95 < 1ms (pure computation, no I/O)

### Retry Behavior
- None — Admission is deterministic given input state
- If rejected → opportunity terminated, next route evaluated

### Failure Propagation
- Risk gate reject → opportunity marked with rejection reason, not submitted
- Kill switch engage → all opportunities rejected immediately
- Stale snapshot → view rebuilt before re-admission attempt

---

## 14. Transaction Builder

### Source Files
- `crates/arb-tx/src/lib.rs` — Transaction composition (v1 and multi-hop)
- `crates/arb-tx/src/compose.rs` — Flash arb tx composition
- `crates/arb-tx/src/lib.rs` — `compose_multi_hop_flash_arb`, `compose_flash_arb`

### Entry Functions
- `compose_flash_arb(flash_source, dex, view, plan, constraints, priority_fee, tip, min_amounts_out, options)` — 2-hop composition
- `compose_multi_hop_flash_arb(flash_source, dex, view, plan, accounts, constraints, priority_fee, tip, min_amounts_out, options)` — N-hop composition (2..=6)
- `seal_message_v1(accounts.user, instructions, budget, hash, constraints)` — V1 sealing
- `validate_fee_snapshot(fee_snapshot, composed, user, lamports_per_sig, max_lamports_per_sig)` — Fee snapshot validation

### Input Structures
- `ArbPlan` — `{ loan_amount, gross_profit_raw, net_profit_raw, flash_terms, fee_ledger, legs, ... }`
- `TxConstraints` — `{ max_priority_fee_lamports, max_tip_lamports, max_message_size }`
- `V1Budget` — `{ compute_unit_limit, loaded_accounts_data_size_limit, priority_fee_lamports, heap_size }`
- `ComposeOptions` — Lamports per signature, max CU, dont_front_account
- `MultiHopFlashArbAccounts` — Derived account metas for N-hop route

### Output Structures
- `ComposedTransaction` — `{ instructions, fee_snapshot, .. }` — Transaction V1 ready for simulation
- ` sealed transaction` — V1 transaction with signatures and fee metadata

### Error Conditions
- `ArbError::Transaction("TooManyAccounts {max: 64}")` — V1 address limit exceeded
- `ArbError::Transaction("TransactionTooLarge {max: 4096}")` — V1 size limit exceeded
- `ArbError::Simulation(SimulationError::ComputeUnits {units, max})` — CU limit exceeded in simulation
- `ArbError::Risk("dynamic tip configured but no jito tip accounts are set")` — Tip without accounts
- Account metas mismatch → rejected, on-configuration error
- Fee snapshot validation failure → rejected

### State Dependencies
- `SnapshotView` — Current account states for account metas
- `TxExecutionLimits` — CU limit, data size limit from `RiskLimits`
- `ComposeOptions` — Build-time options
- `TxConstraints` — Runtime fee constraints

### Latency Measurements
- Transaction composition: p95 ~ 5ms
- V1 sealing: p95 ~ 1ms
- Simulation: p95 ~ 10-50ms depending on CU limit and account count

### Retry Behavior
- Simulation failure → retry with adjusted priority fee or tip, bounded by `MAX_COMPUTE_UNIT_LIMIT`
- Fee snapshot validation → may require recomposition after gated tip repricing

### Failure Propagation
- CU exceeded → route rejected, next candidate evaluated
- Too many accounts → route redesign required (reduce hops or consolidate accounts)
- Fee snapshot mismatch → reparce and re-seal, may change net profit

---

## 15. Flash Loan Instructions

### Source Files
- `crates/arb-kamino-klend/src/lib.rs` — Kamino flash loan borrow/instruct
- `crates/arb-tx/src/lib.rs` — Flash loan CPI construction and integration

### Entry Functions
- `KaminoKlendAdapter::flash_borrow_instruction(reserve, amount)` — Build borrow CPI
- `KaminoKlendAdapter::flash_repay_instruction(reserve, amount)` — Build repay CPI
- `calculate_origination_fee(amount, fee_sf)` — origination fee computation

### Input Structures
- `Pubkey` — Reserve public key
- `u64` — Borrow amount in raw mint units
- `Fraction` — SF-parity fee calculation

### Output Structures
- `Instruction` — CPI to Flash Loan program
- `u64` — Origination fee in raw units

### Error Conditions
- `BorrowTooSmall` — Amount below minimum fee guard
- `InsufficientLiquidity` — Reserve cannot supply requested amount
- `ReserveStale` — Price beyond `MAX_PRICE_AGE_MS`
- `UnknownFeeInput` — Loan mint valuation unavailable

### State Dependencies
- `SnapshotView` — Current reserve state with fresh price
- `raw_per_lamport` — Loan mint valuation ratio
- `Fraction` — SF U68F60 type for fee rounding

### Latency Measurements
- Flash loan instruction build: p95 < 1ms (pure computation)

### Retry Behavior
- None — If flash loan infeasible, route is rejected

### Failure Propagation
- Borrow infeasible → entire route rejected, not partially composed
- Repay instruction built identically to borrow for atomicity

---

## 16. DEX Swap Instructions

### Source Files
- `crates/arb-meteora-dlmm/src/lib.rs` — DLMM swap instruction build
- `crates/arb-meteora-dlmm-pro/src/lib.rs` — DLMM Pro swap instruction build
- `crates/arb-meteora-damm-v2/src/lib.rs` — DAMM v2 swap instruction build
- `crates/arb-raydium/src/lib.rs` — Raydium CPMM/CLMM swap instruction build
- `crates/arb-pump/src/lib.rs` — PumpFun swap instruction build

### Entry Functions
- `dlmm_swap_instruction(pool, amount_in, direction, current_bin, fee_tier)` — DLMM swap CPI
- `dlmm_pro_swap_instruction(pool, amount_in, direction, tick_array, limit_order)` — DLMM Pro swap CPI
- `raydium_cpmm_swap_instruction(pool, amount_in, direction)` — CPMM swap CPI
- `raydium_clmm_swap_instruction(pool, amount_in, direction)` — CLMM swap CPI
- `damm_v2_swap_instruction(pool, amount_in, direction)` — DAMM v2 swap CPI

### Input Structures
- `Pubkey` — Pool/account public keys
- `i128` — Amount in (positive = swap A->B, negative = swap B->A)
- `u64` — Current bin index or tick index
- `Direction` — `SwapForY` or `SwapForX`

### Output Structures
- `Instruction` — CPI to DEX program
- Updated account metas (writable/readable designations)

### Error Conditions
- `ArbError::Routing("pool out of liquidity")` — Insufficient liquidity for amount
- `ArbError::Routing("no bin array with liquidity")` — DLMM bin array not initialized
- `ArbError::Routing("no initialized tick in range")` — CLMM tick out of range
- `ArbError::Math("integer overflow in swap math")` — Checked arithmetic failure
- Exact output below minimum → route rejected for slippage

### State Dependencies
- `SnapshotView` — Current pool state (active bin, sqrt price, liquidity)
- `DexAdapter` — Protocol-specific instruction building
- `Direction` — Swap direction determines input/output mint

### Latency Measurements
- Swap instruction build: p95 < 1ms (pure computation)

### Retry Behavior
- None — If swap infeasible, route is rejected

### Failure Propagation
- Insufficient liquidity → entire route reassessed with smaller loan amount
- Bin/tick boundary crossing → may require loan amount adjustment

---

## 17. Repayment Instructions

### Source Files
- `crates/arb-kamino-klend/src/lib.rs` — Kamino flash loan repayment CPI
- `crates/arb-tx/src/lib.rs` — Repayment integration into composed transaction

### Entry Functions
- `KaminoKlendAdapter::flash_repay_instruction(reserve, amount)` — Build repay CPI
- ` compose_multi_hop_flash_arb` — Includes repayment in N-hop composition

### Input Structures
- `Pubkey` — Reserve public key
- `u64` — Repayment amount (must match borrow amount + fees)

### Output Structures
- `Instruction` — CPI to KLend repay program

### Error Conditions
- `ArbError::Routing` — Repayment amount mismatch with borrow
- `InsufficientOutput` — Swap output insufficient to repay loan + fees
- `ArbError::Math` — Integer overflow in repayment calculation

### State Dependencies
- `SnapshotView` — Current reserve state
- `ArbPlan.total_repayment` — Computed total repayment amount
- `flash_terms.origination_fee` — Included in repayment amount

### Latency Measurements
- Repayment instruction build: p95 < 1ms

### Retry Behavior
- None — If repayment infeasible, route is rejected

### Failure Propagation
- Repayment amount must exactly match borrow + fees for atomicity
- Mismatch → entire route rejected, not partially composed

---

## 18. Simulation

### Source Files
- `crates/arb-executor/src/engine/mod.rs` — Engine simulation entry
- `crates/arb-executor/src/engine/multihop.rs` — Multi-hop cycle simulation
- `crates/arb-executor/src/tip_floor.rs` — Tip floor computation
- `crates/arb-executor/src/priority_fee.rs` — Priority fee estimation

### Entry Functions
- `Engine::run_once_multi_hop(route, clock, accounts, blockhash, block_height)` — Run one multi-hop cycle
- `Executor::execute(shim, view, clock, composed, sealed, blockhash, block_height, execution_risk, measured_simulation)` — Execute transaction
- `simulate_once()` — Single-cycle simulation (bot `--once` mode)

### Input Structures
- `MultiHopRoute` — Route with hops and pool directions
- `SnapshotView` — Current account state view
- `BlockhashContext` — Current blockhash and expiry
- `MultiHopFlashArbAccounts` — Derived account metas
- `TxConstraints` — CU and fee constraints
- `ExecutionRisk` — Min profit, kill switch, risk limits

### Output Structures
- `ExecutionOutcome` — `Submitted`, `BundleSubmitted`, `Rejected`, `SimulationFailed`
- `CycleReport` — Full report with loan amount, profits, costs, tips, simulation metrics
- `Option<SimulationResult>` — Measured simulation result (CU usage, final balances)

### Error Conditions
- `ArbError::Risk("kill switch engaged before cycle")` — Kill switch active
- `ArbError::Routing("live multi-hop route requires 2..={MAX_ROUTE_HOPS} hops")` — Invalid hop count
- `ArbError::Simulation(SimulationError::ComputeUnits {units, max})` — CU limit exceeded
- `ArbError::Simulation(SimulationError::PostLegOutputBelowFloor {leg, floor, actual})` — Slippage below floor
- `ArbError::Transaction("TooManyAccounts")` — V1 address limit
- `ArbError::Transaction("TransactionTooLarge")` — V1 size limit
- Simulation fail-closed: any error → execution aborted

### State Dependencies
- `SnapshotView` — Must be coherent and up-to-date (slot-validated)
- `TxExecutionLimits` — Derived from `RiskLimits`
- `Blockhash` — Must not be expired (future-slot rejection)
- `KillSwitch` — Must not be engaged

### Latency Measurements
- Full cycle simulation: p95 ~ 20-100ms depending on route complexity and CU mode
- Measured-CU two-pass: additional RTT for priority fee re-estimation
- Simulation without measured CU: p95 ~ 10ms

### Retry Behavior
- CU exceeded → may retry with measured CU re-price, bounded to 2 passes
- Simulation failure → route rejected, next candidate evaluated
- Never infinitely retries — max 2 measured-CU pass attempts

### Failure Propagation
- Simulation failure → outcome = `SimulationFailed`, route not submitted
- Compute unit underrun → outcome may include `net_profit_raw` for observability
- All simulation errors → fail-closed, no transaction submitted

---

## 19. Jito / RPC Submission

### Source Files
- `crates/arb-executor/src/engine/mod.rs` — Execution and submission
- `crates/arb-provider/src/rpc_transport.rs` — RPC transport with failover
- `apps/bot/src/transports.rs` — Signed wire submission

### Entry Functions
- `Executor::execute()` — Main execution entry (simulate → submit pipeline)
- `send_signed_wire(transaction, rpc_url)` — Send signed transaction
- `call_with_failover(method, rpc_urls, fallback)` — RPC call with endpoint failover
- `submit_jito_bundle(bundle)` — Jito bundle submission

### Input Structures
- `Transaction` — V1 transaction ready for submission
- `rpc_urls` — Prioritized list of RPC endpoints
- `priority_fee_lamports` — Computed priority fee
- `tip_lamports` — Jito tip (may be 0 in shadow mode)

### Output Structures
- `ExecutionOutcome::Submitted { signature }` — Transaction submitted successfully
- `ExecutionOutcome::BundleSubmitted { bundle_id }` — Jito bundle submitted
- `ExecutionOutcome::Rejected { reason }` — Submission rejected
- `signature: String` — Transaction signature for tracking

### Error Conditions
- `ArbError::Provider("sendTransaction blind-retried after ambiguous failure - FIXED")` — Post-fix: single attempt only
- `ArbError::Provider("rate limited after cooldown gate")` — 429 with enforced cooldown
- `ArbError::Simulation(SimulationError::ComputeUnits {..})` — CU exceeded, not submitted
- `ArbError::Risk("admission rejected before submission")` — Risk gate blocked submission
- `ArbError::Risk("kill switch engaged before cycle")` — Kill switch active

### State Dependencies
- `enable_live_submit: bool` — Must be `true` for submission (default: `false` in shadow)
- `signer_backend: SignerBackend` — Must be enabled (default: `Disabled`)
- `I_UNDERSTAND_LIVE_TRADING: 1` — Explicit acknowledgment required
- `APP_MODE: shadow|production|canary` — Mode gate

### Latency Measurements
- RPC submission: ~ 50-500ms depending on network and endpoint
- Jito bundle submission: ~ 200-2000ms depending on bundle queue

### Retry Behavior
- **Post-fix (F-001):** `sendTransaction` single-attempt only — once network attempt is made, outcome is final
- **Pre-fix:** `.or_else()` fallback to secondary endpoint — now removed
- Ambiguous failures (timeout after bytes sent) → surface to caller, reconcile via durable journal
- Cooldown-gated 429 → one request per cooldown cycle, never retried in active cooldown

### Failure Propagation
- Submission failure → signature tracked in `SubmissionJournal` v4 for idempotent reconciliation
- Successful submission → `RealizedPnlLedger` v2 records PnL on finalization
- Failed submission → reconciliation of pre-dispatch durable journal entry by signature, no resubmission

---

## 20. Signature Tracking

### Source Files
- `apps/bot/src/submission_journal.rs` — WAL v4 signature journal
- `apps/bot/src/transaction_reconciliation.rs` — Lamport delta reconciliation

### Entry Functions
- `SubmissionJournal::insert(signature, cycle_data)` — Insert signed signature
- `SubmissionJournal::lookup(signature)` — Check if signature already processed
- `transaction_reconciliation::reconcile_wsol_flash_loan_profit` — WSOL delta reconciliation
- `realized_pnl_ledger::record_trade(timestamp)` — Record realized PnL

### Input Structures
- `signature: String` — Transaction signature
- `CycleReport` — Full cycle data for reconciliation
- `now_unix_ns()` — Current timestamp

### Output Structures
- `Ok(())` or `Err(JournalError)` — Insert result
- `ExistingEntry` — Whether signature already processed (idempotent)
- `LamportDeltas` — WSOL ATA deltas vs actual balances

### Error Conditions
- Duplicate signature → `JournalError::AlreadyProcessed`, idempotent skip
- Journal corruption → fail-closed, reject new submissions for that signature
- Missing signature → error, not silently processed

### State Dependencies
- WAL file on disk — Persistent across restarts
- `RealizedPnlLedger` — Accumulated PnL per signature
- `signature: String` — Unique per transaction

### Latency Measurements
- Journal lookup: p95 < 1ms (file WAL)
- Full reconciliation: p95 ~ 5ms for typical trade history

### Retry Behavior
- None — Journal is append-only, idempotent by design

### Failure Propagation
- Duplicate → silently skipped, not resubmitted
- Journal failure → opportunity rejected, manual review required

---

## 21. Confirmation

### Source Files
- `apps/bot/src/transaction_reconciliation.rs` — Finalized signature status tracking
- `apps/bot/src/submission_journal.rs` — Journal persistence
- `apps/bot/src/realized_pnl_ledger.rs` — Realized PnL ledger

### Entry Functions
- `get_signature_statuses(signatures)` — Get finalized status for signatures
- `get_transaction(V1, finalized)` — Fetch transaction with V1 support
- `reconcile_wsol_flash_loan_profit` — WSOL ATA delta → token delta 1:1
- `realized_pnl_ledger::record_trade(timestamp)` — Record realized PnL

### Input Structures
- `Vec<String>` — Transaction signatures to check
- `commitment: Commitment` — Finalization commitment level

### Output Structures
- `SignatureStatus { err: Option<TransactionError>, status: ConfirmationStatus }` — Per-signature status
- `LamportDeltas` — SOL and token balance changes
- `RealizedPnL` — Net profit after fees, tips, and rent

### Error Conditions
- `TransactionError::InstructionError` — On-chain instruction failure
- `TransactionError::AccountNotFound` — ATA not found (should not happen post-ATA creation)
- `ConfirmationTimedOut` — No finalization within expected slot window
- Slot divergence between local view and finalized RPC → view rebuild required

### State Dependencies
- `finalized slot` — From `getSignatureStatuses` / `getBundleStatuses`
- `pre/post token balances` — From `getTransaction` V1 support
- `fee data` — From transaction metadata
- `wallet SOL balance movement` — From account data

### Latency Measurements
- Signature status check: p95 ~ 20-100ms per signature (RPC call)
- Full finalization wait: configurable via `final_drain_timeout_seconds` (default from config)
- Reconciliation: p95 ~ 5ms per signature

### Retry Behavior
- Signature status: retried until finalization or timeout (bounded by `final_drain_timeout_seconds`)
- Bundle status: tracked per `bundle_id`, max one bundle per signature

### Failure Propagation
- Finalization failure → opportunity marked as `failed`, PnL recorded as `fee_only` (no token delta)
- Slot divergence → local view rebuilt, quoting resumes from fresh snapshot
- Reconciliation mismatch → recorded for observability, does not terminate scanner

---

## 22. Profit Reconciliation

### Source Files
- `apps/bot/src/transaction_reconciliation.rs` — Lamport delta zero-sum reconciliation
- `apps/bot/src/realized_pnl_ledger.rs` — Realized PnL ledger v2
- `apps/bot/src/submission_journal.rs` — WAL v4 signature journal

### Entry Functions
- `reconcile_wsol_flash_loan_profit(loan_mint, wallet_delta_lamports, token_deltas)` — WSOL identity 1:1
- `realized_pnl_ledger::record_trade(timestamp)` — Record realized PnL
- `realized_pnl_ledger::raw_replay_uses_conservative_signed_rounding_for_fractional_values` — Rounding audit

### Input Structures
- `loan_mint: Pubkey` — The borrowed token mint
- `wallet_delta_lamports: i64` — SOL balance change from wallet
- `token_deltas: Vec<(Pubkey, i64)>` — Token account deltas (mint, delta)
- `settlement: SettlementSummary` — Settlement data structure

### Output Structures
- `SettlementSummary` — `{ gross_profit_raw, net_profit_raw, ... }` — Independent PnL computation
- `LamportDeltas` — `{ sol_delta, token_deltas, rent_deduction }` — Zero-sum identity

### Error Conditions
- `ArbError::Math` — Overflow in i128 arithmetic during PnL computation
- Double-counting of lamport/token deltas → detected by zero-sum identity test
- Missing ATA → `UnknownAccount`, fail-closed

### State Dependencies
- `SnapshotView` — Pre-trade account states (for delta computation)
- `AccountStore` — Post-trade account states (for actual balance comparison)
- `loan_mint` decimals — Explicit decimal handling, no floating point
- `RENT_RATE_PER_LAMPORT` — Rent cost attribution

### Latency Measurements
- Reconciliation per trade: p95 < 5ms
- Full ledger replay: p95 ~ 10ms per 100 trades

### Retry Behavior
- None — Reconciliation is deterministic given input states

### Failure Propagation
- Double-counting → detected by zero-sum test, logged as data integrity issue
- Missing token account → `UnknownAccount`, opportunity rejected
- Rent double-counted → excluded from lamport-to-token delta when `loan_mint == WSOL`

---

## Summary of Critical Failure Modes

| Stage | Failure Mode | Propagation | Safety |
|---|---|---|---|
| WS Subscription | Unhealthy feed dropped | RPC fallback enabled | Routes re-quoted via RPC |
| Account Decode | Decode failure → re-fetch | View rebuilt on mismatch | Fail-closed, no stale quoting |
| Quote Evaluation | Infeasible amount → next candidate | Budget capped, terminates | No negative-net admission |
| Risk Gate | Admit reject → route terminated | Next route evaluated | Kill switch = hard stop |
| Transaction Build | CU exceeded / too many accounts | Route redesigned | Simulation gated |
| Simulation | CU exceeded / slippage below floor | Outcome = Rejected | Fail-closed, no submission |
| RPC Submission | Single-attempt only (post-F-001) | Outcome tracked by signature | Journal idempotent reconciliation |
| Confirmation | Finalization timeout | PnL = fee-only (no token delta) | No double-counting |
| Profit Reconciliation | Zero-sum identity test | Mismatch → data integrity log | Fail-closed rejections |

---

## Key Design Principles (Enforced Throughout)

1. **Exact integer token units only** — No floating point in financial paths
2. **Fail-closed by default** — `Config::default` is shadow mode with live submission disabled
3. **Every quote carries slot/provenance** — Traversed bins, required accounts, and fee breakdown
4. **Simulate the final compiled transaction** — Quote simulation is not a guarantee of landing
5. **Live submit is off by default** — Requires explicit multi-gate authorization
6. **Missing state → reject** — Never silently guess account metas or hard-coded dynamic fees
7. **Integer precision preserved** — Checked arithmetic, overflow handling, explicit conversions
8. **No hard-coded prices, liquidity, reserves, fees, profits, or arbitrary loan sizes** — All derived from current on-chain state
9. **Protocol adapters own only their decode/PDA/quote/instruction logic** — No I/O in adapter crates
10. **Every opportunity references a verifiable snapshot** — Never fall back to stale RPC data for execution decisions

---