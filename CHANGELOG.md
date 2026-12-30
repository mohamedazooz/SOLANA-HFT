# Changelog

All notable changes to this project are documented here. Format: Keep a Changelog; versioning: SemVer. Newest first.

## [Unreleased]

### Added/Changed — 2026-12-30 (Phase 3: controlled WS fault injection, stage profiling, obsolete-work cancellation)

- **Env-gated fault injection (`scan_multi`, default OFF)**: `SCAN_FAULT_INJECT_SHARD/AFTER_SECS/RESTORE_AFTER_SECS` shut down this scanner's own target-shard connection (new additive `SolanaWebSocketProvider::close()` in `arb-ingestion`) and restore it on a fresh provider with bounded 5s retries. Read-error poll paths now use the same scoped degrade/uncertain policy as `Disconnected` events. Evidence: healthy shard +312 slots and +19 jobs during a 45s injection window with the store degraded-but-certain.
- **Per-stage snapshot latency (`snapshot.rs`)**: `provider_selection_cpu`, `account_batch_fetch_rpc`, `provider_attempt_total_rpc`, `snapshot_assembly_cpu`, `snapshot_validation_cpu` sampled (p50/p95/p99/count) into the final report. Finding: RPC fetch dominates (p50 119–398ms); assembly/validation/selection CPU ≤41µs p50.
- **Obsolete-work cancellation (`quote_workers.rs`)**: workers check the shared route-revision snapshot before any RPC fetch; moved-on tasks cancel as counted fast-rejects (15–42 per shadow run) instead of spending snapshot fetches whose results harvest would discard.
- **Curated priority scheduling**: routes touching JUP/WBTC/ZEC/PUMP pools admit at WS-triggered tier in curated mode (WBTC/SOL reached exact quote). Live check: ANT and NVDAx mints exist on-chain and DLMM/Raydium pools exist — Phase-2 absence was local-inventory only.
- **Kamino fee probe (`examples/kamino_fee_probe.rs`)**: decodes all 58 primary-market reserves with the real adapter; WSOL reserve raw fee equals the env floor exactly (0.001%), most reserves are 0 (the Dec-29 sample), a few are 0.3%. Discrepancy resolved as per-reserve heterogeneity; no fee behaviour changed.
- **Hermeticity**: env-test guard also clears this phase's scanner/probe keys.

### Added/Changed — 2026-12-30 (Phase 2: WS resilience, quote-latency split, curated coverage)

- **F-01 WS recovery resilience (`scan_multi`)**: per-shard slot heads (one dead `slotSubscribe` stream no longer freezes the global head); single-shard disconnects degrade to per-route HTTP snapshots instead of marking the global store uncertain (total outage still fails closed; only the dead shard's observation evidence is cleared); watermark recovery probes bypass ordinary quote-provider cooldown with a bounded plan (all healthy providers + at most one cooled probe per round, primary first); fixed 2s retry replaced by bounded exponential backoff + jitter (2s→30s cap); recovery failures are typed/counted (`transport_error`, `http_429`, `http_403`, `provider_cooldown`, `slot_lag`, `clock_decode_failure`, `timeout`, `no_available_provider`) and single-line sanitized. Same-slot/same-provider coherence gates unchanged.
- **F-02 latency accounting (`scan_multi/run/scheduler.rs`, `quote_workers.rs`)**: fast-rejects (worker never reached an RPC snapshot fetch, e.g. WS-uncertain) are sampled separately from genuine exact quotes, excluded from AIMD adaptation, and per-family (DEX-pair) p50/p95/p99 + fast-reject counts are emitted in the scheduler summary. AIMD window floor remains the worker count.
- **F-03 curated target-market inventory (`scan_multi/curated.rs`, `SCAN_CURATED_MARKETS=1`)**: monitored pools restricted to the 8 tasked pairs (mints from verified `arb-pool-filter::majors`); final report carries a per-market funnel ending in an explicit typed state (exact-quoted/gross/net unprofitable, marginal rejected, route-graph disconnected, no supported pool, or deferred with a typed missing-data reason).
- **P3 test hermeticity (`arb-config`)**: `env_test_lock` now snapshots and clears ambient config keys (`APP_MODE`, `CONFIG_PROFILE`, endpoints, live gates, …) for the test's duration and restores them on drop; `cargo test --workspace` passes under a hostile ambient shadow/production env mix (previously 5 failures).

### Fixed — 2026-12-29 (final correctness audit: clippy-for-workspace clean)

- `crates/arb-strategy/src/graph/depth_sizing.rs`: `numerator % denominator == 0` → `is_multiple_of` (zero-denominator guard already present) and `#[allow(clippy::too_many_arguments)]` on `map_depth_boundary_to_loan_with_profile`, matching the codebase pattern on compose fns. `cargo clippy --workspace --all-targets -- -D warnings` now exits 0 (previously failed on these two lints). No behavior change; `arb-strategy` tests re-run green.

### Fixed/Changed — 2026-12-29 (market data & scanner throughput completion: WS activation, snapshot coherence, queue backpressure, selective multi-hop)

- **Scaled subscribe-ACK timeout (`arb-ingestion/data_feed.rs`):** the fixed 30s per-batch wait guaranteed timeouts when subscribing ~1,000 keys under Helius' per-endpoint token bucket (8 rps). New pure helper `scaled_subscribe_ack_timeout_ms` budgets bucket time + pacing batches + ACK deadline + margin (clamped 30s–900s); subscribe/logs use it; removed the obsolete fixed-timeout constant.
- **WS activation preserved (`scan_multi/run/entry.rs`, `run/ws.rs`):** subscribe-error feeds are now retained (intent/fan-out continues in background) instead of dropped, so reports no longer permanently show `no_subscription_intent` after a transient subscribe failure. On provider `-32006` "Too many subscriptions on the connection", the connection is dropped and the chunk is split depth-first on fresh connections (min split 100, bounded by the connection cap). Initial shard size is capped at 200 keys (`MAX_INITIAL_WS_SHARD_KEYS`) with a log line when config exceeds it.
- **Route attribution in streamed events (`evaluation.rs`):** `route_hops` (pool/dex/mints/amounts), `route_dexes`, `loan_mint`, `flash_reserve`, `intermediate_mint`, `quote_slot` and `profitability_classification` are now cloned into every streamed event. (WorkerEmitted `quote_rejected` events may still lack attribution.)
- **Continuous fee refresh (`pricing.rs`):** a once-only background refresher thread maintains global Clock-sentinel priority-fee samples (~5s); fresh global samples outrank stale per-route cache entries (label `global-clock-sentinel-fresh`). Jito tip remains zero with bundles disabled.
- **Selective multi-hop (`candidates.rs`):** tier-2 always; tier-3 via depth-capped DFS when `max_hops>=3`; tier-4 only with `SCAN_ENABLE_4HOP=1` (budget = tier3/2); hops≥3 require ≥2 distinct DEXs (single-DEX cycles rejected).
- **Shadow evidence (2026-12-29, targeted inventory, release, 3 hops, 4-hop off):** WS healthy throughout (1,704 confirmed accounts, 9 shards ×200; 2,533+ cumulative ACKs; 11,455 pool notifications; head slot 487,414,999). Snapshot-coherence quote rejects fell from 1,868 (pre-fix HTTP mode) to 3. Queue `full_total` 22.7M → 40,761 (20,792 coalesced). Reevaluation latency p50 17.2s → 4.6s. 537 events: 319 exact-quoted, 48 marginal-rejected, 170 quote-rejected; classifications `UNPROFITABLE_GROSS` 314 / `UNPROFITABLE_AFTER_FLASH_FEE` 48 / `UNPROFITABLE_AFTER_NETWORK_FEES` 5; zero profitable (best net −29,994 lamports, gross +6). Fee sources: global sentinel fresh 117 + converted 76 vs flat-fallback now minority; tip-positive events 0. The foreground run was terminated externally by the agent harness at ~31 min (before watch expiry), so a clean-exit final-report object was not captured from it (`artifacts/shadow-phase2-targeted-20261229.jsonl`); a Task-Scheduler rerun for clean exit was launched and confirmed WS-healthy (1,073 accounts, 6 shards).

### Added/Changed — 2026-12-29 (live market intelligence: profitability classification + operator priority pairs)

- **Unified profitability classification (`arb-strategy::classify_profitability`)**: every exact-quoted candidate is assigned exactly one of 13 states (`UNPROFITABLE_GROSS`, `UNPROFITABLE_AFTER_FLASH_FEE`, `UNPROFITABLE_AFTER_NETWORK_FEES`, `UNPROFITABLE_AFTER_JITO`, `INSUFFICIENT_LIQUIDITY`, `STALE_MARKET_DATA`, `INVALID_ROUTE`, `INSUFFICIENT_BORROW_LIQUIDITY`, `INSUFFICIENT_WALLET_FUNDING`, `EXACT_QUOTE_FAILED`, `OPTIMIZER_UNVERIFIED`, `PROFITABLE_SHADOW`, `PROVISIONAL_PROFITABLE`) from a single raw-unit waterfall (gross edge → after flash fee → after base+priority → after Jito tip) gated by the caller's configured minimum — thresholds are never lowered by the classifier. `PROFITABLE_SHADOW` additionally requires independent simulation/re-evaluation; otherwise a above-minimum candidate is `PROVISIONAL_PROFITABLE`. Scanner reports carry `profitability_classification` plus per-stage raw values (additive; existing status strings unchanged); the pre-quote marginal-reject report carries the entailed `UNPROFITABLE_AFTER_FLASH_FEE`. ATA rent appears in no stage.
- **Operator priority pairs completed (`arb-pool-filter::majors`)**: ZEC, ANT, NVDAx and PUMP added to the major catalog with mint addresses/decimals verified live 2026-12-29 via on-chain MPL metadata (ZEC `A7bdiYdS…` 8dp classic SPL; ANT `ANTBTZQ1…` 6dp, NVDAx `Xsc9qvGR…` 8dp, PUMP `pumpCmXq…` 6dp, all Token-2022), plus pairs ZEC/SOL, ANT/USDC, NVDAx/SOL, WSOL/PUMP. SOL/USDC, SOL/USDT, JUP/SOL, WBTC/SOL were already catalogued. Cataloguing prioritizes discovery/filtering only — pools still must pass decode, tradability and exact-quote gates (Token-2022 extension rejection unchanged).

### Added/Changed — 2026-12-29 (dynamic transaction cost engine: unified FeeSnapshot)

- **Unified `FeeSnapshot` (`arb-strategy`)**: one immutable per-evaluation snapshot (base fee from billed signature count incl. precompile verifications, absolute V1 priority total, tip, version, CU limit, sources, observation timestamp, fallback flags, bundle flag) now backs borrow-size optimization, net-profit/selection, and composition validation. Repricing (gated tip, measured-CU priority) constructs a new snapshot and re-verifies the route; snapshots never mutate. `validate_fee_snapshot` in `arb-tx` recomputes the base fee from the actual composed instructions and rejects any optimizer↔builder divergence.
- **Base fee**: no longer a flat 5,000-per-transaction assumption — `lamports_per_signature × (required signers + precompile verifications)`, checked, enforced identically in scanner, executor, and builder.
- **Priority fee**: Legacy/V0 `ceil(price × CU_limit / 1e6)` and V1 absolute totals are now distinct typed paths (`legacy_priority_fee_lamports` vs `v1_total_from_cu_price_samples` converting `getRecentPrioritizationFees` per-CU samples at a configurable percentile with cap + explicitly labeled flat fallback). Scanner and the executor's landed-total estimator share `percentile_nearest_rank`.
- **Jito tip**: `TipFloorSnapshot` gains p90 (read if published, else p75 fallback); tip is zero when bundle execution is disabled (enforced at snapshot construction and scanner policy); tip accounts remain allowlist-validated before signing.
- Scanner reports carry a `fee_snapshot` object (final tip-convergence values) in diagnostics and at top level.

### Changed — 2026-12-29 (ATA rent removed from route profitability; wallet ATA inventory + dust cleanup planning)

- **Route profitability:** ATA rent is no longer deducted anywhere — not in the scanner (`pricing.rs`/`evaluation.rs` selection, floor classification, ranking), not in `ExternalCosts` (network + priority + tip only, unchanged), and not at execution. This supersedes the 2026-12-28 "ATA rent (scanner cost model)" entry below. Minimum-profit thresholds are unchanged; reports now carry `ata_rent_deducted_from_route_profit: false` and `trading_net_profit_lamports`. Ex-post journal ATA rent deltas remain balance-movement bookkeeping, never trading PnL.
- **ATA inventory (`arb-tx::ata_inventory` + bot `AtaInventoryManager`):** pure cache keyed by (owner, mint, token program) in `arb-tx` (deduped requirements, missing-only idempotent creation plans, typed insufficient-SOL readiness error, separated `AtaAccountingMetrics`); bot layer fetches `getTokenAccountsByOwner` for SPL + Token-2022 at startup, observes fresh cycle snapshots, gates execution on wallet SOL covering actual missing-ATA funding, and refetches after successful finalized transactions. Missing-ATA creation instructions themselves are unchanged.
- **Dust cleanup (plan-only):** `DustCleanupPlan`/`DustCleanupPolicy` close-screen zero-balance unprotected accounts only (WSOL native close recovers wrapped SOL + rent; Token-2022 extension-bearing accounts fail closed; nonzero dust is never burned/transferred/swapped). Startup logs closable counts and estimated recoverable rent; nothing is submitted or closed automatically. Recovered rent is recorded separately from trading PnL.
- **Pre-existing dirty-tree repair:** `universe.rs` test wrappers for `pool_from_*_counted` recursively called themselves (duplicate definitions, broke compilation); production functions renamed to `*_result`, wrappers now delegate. No behavior change intended.

### Fixed/Changed — 2026-12-28 (production readiness: ACK-poison isolation, partial HTTP recovery, ATA rent, V1 priority-fee conversion, DAMM RateLimiter flat cliff, PS discovery parity)

- **ACK poisoning (`arb-ingestion/data_feed.rs` + vendor patch):** subscribe tasks no longer time out internally (dropping the SDK future on a live socket poisoned the whole shard). Spawn/wait are split: handles register before ACKs, the waiter enforces the batch deadline, expiry becomes a deliberate session rebuild with awaited teardown aborts, and a session-alive flag stops late ACKs forwarding into dead epochs. The vendored `solana-pubsub-client` now discards a dropped-receiver ACK instead of breaking `run_ws`.
- **Partial HTTP recovery:** scanner watermark recovery is gated on store uncertainty alone (atomic Clock-consistent replace + explicit epoch clear; per-route same-slot re-validation unchanged; WS-fed live views remain all-shards-gated). Bot recovery gates on the Clock shard being healthy + ACK-confirmed (`ShardedAccountFeed::clock_shard_live`) and only re-enters `Live` when that still holds post-rebuild.
- **Admission:** per-tick admission is scheduler-bound (default 64, clamp 1..=64), no longer min-capped by worker count; memory stays bounded by scheduler capacity + candidate cap.
- **ATA rent (scanner cost model):** `ExternalCostQuote` carries gross/recoverable/net rent for loan+mid ATAs (worst-case assumed missing; locked = loan + Token-2022 intermediates, recoverable = classic intermediates closed in-tx). Locked rent converts ceiling-wise and is deducted before selection/floor classification; recoverable rent is reported, never deducted or double-counted with the journal's ex-post delta.
- **V1 priority fee:** the scanner charge is now `min(max(flat_fallback, ceil(sample_rate × CU_limit / 1e6)), cap)` when cached per-CU samples exist (V1 `priorityFee` is a lamport total), with `priority_fee_basis` (`flat_fallback`/`sample_converted`/`fixed_override`) reported distinctly. Never below the flat fallback; the executor's separate landed-total percentile is unchanged.
- **DAMM v2 RateLimiter:** removed the blanket rejection — cp-amm 0.2.6 (mainnet 2026-12-23) charges `cliff_fee_numerator` flat, so quoting, swap2 building, and spot-filter pricing now include those pools at the exact flat fee.
- **ShardedAccountFeed:** lifecycle aggregation passthroughs (`subscription_lifecycle_snapshot`, `confirmed_subscription_count`, `clock_shard_live`) with a pure-fold aggregator; bot tick summary logs lifecycle/state fields.
- **PowerShell discovery parity (`scan_multi.ps1`):** ≥100 ms `*.meteora.ag` pacing, retryable-only retries with jitter + Retry-After, per-host breakers, page cache, DAMM-V2/DLMM-Pro/DAMM-V1 degrade-to-incomplete (never throw mid-pagination; fetched pages kept), global (key, dex) dedupe, `source_failures` in coverage, page-size defaults aligned to 100.

### Added/Changed — 2026-12-28 (scanner throughput & market coverage: priority quote scheduler, WS subscription lifecycle, DAMM Data API pacing)

- **Quote scheduler (`scan_multi/run/scheduler.rs`, new):** bounded priority queue between dirty-route selection and the worker pool — near-profit/WS-triggered/refresh/first-quote tiers with liquidity-rank tie-breaks and aging, per-DEX-family fair dispatch with in-flight caps (`SCAN_QUOTE_MAX_INFLIGHT_PER_DEX`), route-level dedup/latest-state coalescing by revision generation, TTL expiry (`SCAN_QUOTE_TASK_TTL_MS`) and revision cancellation at dispatch (stale tasks never spend RPC), adaptive AIMD in-flight window, and separate scheduler-wait / channel queue-wait / execution percentiles. Results channel is now bounded; worker panics are caught and synthesized as rejections instead of stranding routes.
- **Candidate lifecycle (`scan_multi/run/lifecycle.rs`, new):** every route sits in exactly one audited phase (Discovered→Validated→Queued→ExactQuoted/Rejected/Stale/QueueExpired/ProviderFailed/DecodeFailed, plus explicit Deferred). Dead-pool and filter-gate skips now defer with retry instants instead of silently leaving the dirty set; an in-flight stall watchdog (`SCAN_QUOTE_INFLIGHT_STALL_MS`) recovers wedged quotes. Heartbeat/final report carry lifecycle occupancy + transition counters, queue-full events, and the invariant flag.
- **WS subscription lifecycle (`arb-ingestion/data_feed.rs`, additive):** per-account Pending→Confirmed→Healthy(first notification) registry with Failed/TimedOut classification, duplicate suppression counting, pending-expiry sweep (`expire_overdue_pending_subscriptions`), and stall detection. Scanner reports now emit cumulative ACK/timeout/failure/reconnect counters plus lifecycle gauges and a `ws_subscription_health` diagnosis — fixing the accepted/confirmed conflation where the acks field aliased a teardown-zeroed gauge (the 1050-accepted/0-confirmed report shape). Initial confirm wait scales with shard fan-out.
- **DAMM v2 / Data API pacing (`universe.rs`):** global 10 req/s token bucket for `*.meteora.ag` hosts, per-host circuit breakers, page cache (`DISCOVERY_PAGE_CACHE_TTL_SECS`), retry with exponential backoff + deterministic jitter honoring `Retry-After` (429/5xx/transport). DAMM-V2 (like DLMM-Pro/DAMM-V1) is now warn-and-continue with `coverage.complete=false` + recorded `source_failures` instead of aborting the refresh; inventory pools deduped by (key, dex). Scanner on-chain discovery isolates each venue scan the same way (fails only if every venue fails; Kamino reserves remain fatal).
- **Fee valuation fail-closed (`pricing.rs`):** the route WSOL probe now takes the most conservative pool ratio instead of the first working pool, and bridge valuations adopted with no independent reference are marked unverified so callers fail closed (costs incomplete) instead of treating unknown fee inputs as costed. Net-profit formula, floors, and the flat V1 priority-fee charge are unchanged.
- **Offline only:** no live mainnet calls were made for this change; the Phase-8 shadow scan is deferred by user scope decision. Scheduler benchmark (synthetic, no RPC, two runs): 100/500/1,000/5,000 routes enqueue+dispatch+complete in ~2.5–6.3/11.9–21.1/24.7–25.8/187.6–197.3 ms; exact quotes themselves remain RPC-bound and are not represented by these numbers.

### Fixed — 2026-12-28 (CodeRabbit findings: commitment policy, provider rotation, DLMM gross reconstruction, golden refinement)

- **WS commitment single source (`arb-config` validate/env, bot scanner `ws.rs`, `arb-ingestion` docs):** `validate` rejects `processed` for production/canary and `slot_skew_micro_batch_max` outside `1..=64`; env parsing rejects out-of-range micro-batch values instead of silently clamping to 64. The scanner now passes the validated `Config.runtime.ws_commitment` into `connect_ws_shard` instead of re-reading `WS_COMMITMENT` from the environment (unknown values previously fell back to `confirmed` silently). New `.env.example` keys documented.
- **Snapshot provider rotation (`snapshot.rs`):** rotation now pins the ordered head provider (configured primary aligned with the WS feed) and rotates only latency-ordered fallbacks; regression test asserts the primary stays first.
- **Stale-quote coverage (`quote_workers.rs`):** `route_quote_covers_update` returns false for update slot 0 (unknown ≠ covered), so watch-cutoff preserves only quotes strictly newer than an observed update.
- **DLMM Token-2022 gross reconstruction (`arb-meteora-dlmm`):** gross curve output for price impact is reconstructed only when the forward commons fee map is locally unique (`unique_gross_output`); non-unique cases (e.g. 3333 bps flat spots) yield `price_impact_bps = None` instead of a fabricated gross. `amount_out` (already net) unchanged. KB page `05-token-2022.md` updated; no on-chain parity claim added.
- **Golden refinement (`arb-strategy/segments.rs`):** `refine_open_interval_golden` no longer exits after coincident cuts or an infeasible (`None`) probe; remaining interior points are probed within the same step budget.
- **Diagnostics:** `thin_active_bin_capped` gated to `SingleBinLadder` hop 0; `route_reevaluated` events now carry `flash_reserve_available_raw`, `effective_max_borrow_amount_raw`, `reserve_flash_loan_fee_sf`, `effective_flash_loan_fee_sf`. Scanner `load_dotenv` now applies the same sensitive-key blocklist as `scan_multi.ps1` (incl. `DBI_` substring).
- **Verification:** clean-env (no `CONFIG_PROFILE`/`APP_MODE`) `cargo test --workspace --locked`: 1381 passed, 0 failed, 2 ignored; affected-package clippy `-D warnings` clean. Wider shadow scan (MaxPages=20, see final report): 0 positive routes; Kamino `flash_loan_fee_sf=0` confirmed real from live reserves (212/240 fee-zero).

### Added/Changed — 2026-12-24 (engines review vs solana-info; Shadow-only completion)

- **DW-B fee-decay scheduling (`arb-strategy/src/fee_decay.rs`, new):** pure integer 3-regime volatility-reference decay per DLMM KB `04-dynamic-fees.md` (negative elapsed rejects, never clamps), projected total-fee windows at the `filter`/`decay` boundaries, candidate eligibility gates, and a shadow watchlist with any-leg eviction + generation-guarded pop. Scheduling only — projected fees are never quoted; no live trigger evidence yet.
- **Ledger hardening:** `FeeLedger::total_for`/`total_lamports` now saturate at `u128::MAX` instead of wrapping (`arb-types`), with regression test.
- **Regression test:** plan-level flash-fee-subtracted-exactly-once (`final 2000, principal 1000, fee 10 ⇒ net 990`; double subtraction would read 980).
- **Docs corrected to match code** (`docs/audit/ENGINES-REVIEW-2026-12-24.md` is the matrix): `MAINNET_READINESS.md` now states the hard `MAINNET_LIVE_EXECUTION_DISABLED` block, loss limits removed-by-design (`RiskLimits` forces `UNLIMITED_CAP`), canary loss figures are validation bounds not enforced stops, and the V1 priority estimator path; `docs/10-bot-operations.md` now distinguishes `processed` HTTP snapshots from `confirmed` WS subscriptions/discovery; `KNOWN_ISSUES.md` gains O-002/L-005. Scanner live-evidence gates remain open (not unit-test closable).

### Fixed — 2026-12-23 (RUN14 remediation: token flow, snapshot provenance, funnel, DLMM coverage)

- **Second-hop `insufficient funds`:** intermediate-leg `min_amount_out` was slippage-discounted (99.7% at 30 bps) while the next exact-in hop spends the full quoted output, so delivery in `[floor, quote)` passed hop 1 and failed hop 2's balance check (both CLMM→DLMM and DLMM→CLMM). `TxExecutionLimits` now uses exact intermediate floors (`arb-strategy/src/tx_limits.rs`), and `arb-tx::audit_token_flow_continuity` rejects any non-closing floor below the next hop's fixed input at compose time (pre-simulation), for 2-leg and multi-hop plans.
- **Snapshot provenance:** `bundle_live` no longer accepts HTTP-provider or future-slot snapshots (they fall back to the slot-spread-checked `bundle` path). The bot's `confirmed_live_keys` observed set is now populated only by applied WS payloads (`record_ws_account_update`), cleared on epoch reset/recovery — subscription ACKs and HTTP hydration no longer seed it.
- **Funnel reconciliation:** measured-CU and gated-tip reprices revoke `above_min_profit`/`risk_pass`/`execution_eligible` when net drops below the floor; zero-net plans can no longer count as profitable/eligible. Classifier gained `insufficient_liquidity` for commons "Pool out of liquidity", price-impact codes, and `insufficient_funds_token_flow`; optimizer price-impact rejections now enter the failure histogram.
- **DLMM coverage:** an empty bin-array walk without a bitmap extension now yields `MissingAccount(extension)` instead of misclassified `insufficient_bin_array_coverage` (boundary-crossing pools), and discovery tolerates one-sided pools instead of hard-failing reverse-direction probes.
- **`--max-cycles` overshoot:** the limit is now checked before every event-driven cycle inside a tick, not only at tick boundaries (RUN14 `--max-cycles 4` exited at `cycles=5`). Multi-hop scan budget is env-tunable via `MULTI_HOP_SCAN_PER_CYCLE` (default 128, clamped 1..=4096).
- **Verification:** `cargo fmt --check` clean; `cargo test --workspace --all-targets` passed; `RUSTFLAGS="--cfg ci" cargo clippy --workspace --all-targets -- -D warnings` clean (incl. two pre-existing `manual_is_multiple_of` lints in `arb-raydium`/`arb-meteora-dlmm-pro`); release bot built. Shadow validation on 2026-12-23 was blocked by provider transport (all HTTP providers failed the 932-key hydration; WS connects timed out) — no route was priced, selected, signed, or submitted; see final report.

### Fixed — 2026-12-23 (RUN14 follow-up: RPC hydration resilience, DLMM boundary walks, measured-CU funnel test)

- **932-key hydration no longer all-or-nothing:** `RpcFetcher::get_multiple` adaptively halves failing chunks (halves in parallel), issues up to 16 chunks in one wave at 50 keys/batch, and returns partial progress (`None` per failed key) unless every chunk failed. Shadow re-runs: zero provider failures (previously all four providers failed), hydration 94–100% returned, runtime ~187s → ~60–98s for one cycle.
- **Stale optionals no longer poison bundles:** `Engine::bundle_keys` fallback includes optional keys only when their slot lies inside the required keys' slot range; `discover_keys` enrichment passes optionals as optional and tolerates incoherent enrichment bundles (returns bootstrap-derived keys) instead of propagating. Shadow: `ready=4, exact_priced=1, profit_calculated=1, above_min_profit=0, execution_eligible=0, best_net_profit_raw=-1776` — funnel reconciles with the negative best net, and exact quotes now run.
- **DLMM boundary-truncated partial walks:** removed the dead `"BitmapExtensionAccountIsNotProvided"` matches (text absent from pinned commons); exhaustion after a walk truncated at the internal bitmap edge (−512/511) now yields `MissingAccount(bitmap_extension)` instead of illiquidity. Regression test covers both boundary and internal exhaustion.
- **Tests:** scripted fault-injection for `ProviderRegistry` (transient recovery+health reset, immediate 429 cooldown below threshold, malformed-response failover, cooldown expiry); WS→RouteGraph invalidation (`affected_loop_indices`) unit test; end-to-end measured-CU funnel test injecting a landed fee observation between search and reprice (asserts downgrade + revoked counters); `merge_chunk_results` partial-progress test.
- **Warnings:** the earlier `loop_warn_budget` unused-variable warning no longer reproduces under `cargo check -p bot --all-targets`; remaining warnings are the pre-existing gradual `missing_docs` set (~1,264 items workspace-wide, exempted in CI via `--cfg ci`).

### Changed — 2026-12-22 (economics & safety directive: no borrow cap, no loss limits, mainnet-live hard block)

- **No arbitrary borrow cap:** scanner `configured_max_notional_raw` always returns `UNLIMITED` (reserve liquidity is the bound); executor `reserve_capped_sizing_bounds` binds only to live reserve availability; risk gate notional checks removed; canary notional ceilings removed from validation/env clamping. `MAX_NOTIONAL_*` config/env values are parsed-but-ignored (deprecated). Optimizer candidate ladder changed from doubling to a geometric ×1.1 integer ladder so sampling stays scale-invariant (dense at low end) when the domain widens to full reserve liquidity.
- **No daily/hourly financial-loss limits:** `RiskLedger::check` no longer rejects on realized PnL (ledger kept for observability); `RiskLimits::from` forces `UNLIMITED_CAP` for loss fields; defaults changed to unlimited. Technical protections (kill switch, stale-data, duplicate-signature, simulation gate, rolling trade-rate throttle) remain.
- **Mainnet live hard-disabled:** config validation rejects any `mainnet-beta` + `enable_live_submit` with `MAINNET_LIVE_EXECUTION_DISABLED` regardless of mode/signer/ack; `ExecutionPolicy` gained `cluster_is_mainnet_beta` (set from config in bootstrap) forcing `SimulateOnly` at the executor boundary. Devnet live remains available behind the existing conjunction.
- **Send idempotency (G-01):** `send_signed_wire_reconciled` — single attempt, `maxRetries=0`; on ambiguous failure with a known signature it queries `getSignatureStatuses` (read-only) and errors with status + "NOT resubmitted", never blind-retries.
- **No unsafe:** `#![forbid(unsafe_code)]` + `#![warn(missing_docs)]` at every crate root and bot binary; test-only `unsafe {}` env blocks in arb-config unwrapped (edition 2021 safe fns); CI grep gate added. `missing_docs` is exempted in the CI clippy `-D warnings` invocation until the ~1,200 pre-existing undocumented items are covered (gradual adoption).
- **LICENSE:** MIT text added (holder: mohamedazooz, from git metadata), matching workspace `license = "MIT"`.

### Changed — 2026-12-22 (V1-only fee engine, dynamic optimizer hardening, SDK registration)

- **V1-only priority fee (no per-CU derivation):** new `arb_executor::v1_priority` landed-observation estimator — V1 fee is the absolute lamport total in the message config; the estimator takes raw landed totals, groups by writable-account fingerprint, selects the configured percentile (p90 default, preserving prior signal policy), separates raw market estimate from applied fee, clamps to explicit bounds, reports data age/sample counts, applies a stale-observation fallback, and falls back to a flat configured amount (`V1_PRIORITY_FALLBACK_LAMPORTS`, default 25,000) when observations are insufficient. `getRecentPrioritizationFees` per-CU samples are now market-signal provenance only; the legacy `micro * CU / 1e6` helpers are documented signal-only and no production path calls them. Engine installs the estimator in bootstrap and feeds it from finalized reconciliations (actual applied priority fee + requested CU limit per landed tx). Scanner pricing applies the same flat V1 fallback capped by `MAX_PRIORITY_FEE_LAMPORTS`.
- **Canonical net-profit waterfall:** `net_profit_waterfall` in `arb-strategy::costs` is the single subtraction path used by both `evaluate_loop` and multi-hop evaluation — `gross_edge (final_out − principal, already net of DEX/dynamic/transfer fees inside quotes) − flash fee − external costs (base + V1 priority + tip, converted ceiling)`. Regression vectors: gross −20, flash 1, base 5,000/priority 0 → −5,021; priority 7 → −5,028; priority 3,500 → −8,521. `gross_edge_raw()` accessors added on both plan types.
- **Rejection taxonomy:** precise waterfall/V1 codes added to the canonical classifier (`unprofitable_before_network_fees`, `unprofitable_after_flash_fee`, `unprofitable_after_network_fees`, `unprofitable_after_jito_tip`, `insufficient_borrow_capacity`, `v1_size_exceeded`, `compute_limit_exceeded`, `account_limit_exceeded`, `invalid_v1_configuration`, `stale_priority_fee_data`, `invalid_jito_tip`, `simulation_failed`) with stage mapping and tests.
- **SDK registration (single source of truth):** all previously scattered dependency declarations moved into root `[workspace.dependencies]` with identical specs (Cargo.lock unchanged): `commons` (Meteora dlmm-sdk pinned rev), yellowstone-grpc client/proto (pinned tag), anchor-lang 0.31, anyhow, crossbeam-channel, futures, proptest, fixed, ruint, num-bigint/integer/rational/traits, solana-address, spl-discriminator. Every crate now inherits `workspace = true`; zero scattered specs remain.
- **Config:** `V1_PRIORITY_FALLBACK_LAMPORTS` / `V1_PRIORITY_MIN_LAMPORTS` / `V1_PRIORITY_MIN_SAMPLES` parsed from env, validated at startup (min_samples ≥ 1; min ≤ priority cap when set), documented in `.env.example`; `PRIORITY_FEE_PERCENTILE_BPS` retained as market-signal percentile only.
- **Follow-up fixes (same day):** (1) estimator fingerprinting wired end-to-end — engine queries with the route pool set (`priority_fee_for_compute_unit_limit` takes `writable`; two-pool `[pool_a, pool_b]`, multi-hop hop pools) and reconciliation observes under the same pool-pair fingerprint captured from `pending_exposures` before release; (2) hot-path `getRecentPrioritizationFees` fetch skipped when the estimator is installed (samples cannot change the CU-independent amount); (3) measured-mode provisional-zero priority removed — sizing now optimizes against the real quoted V1 fee from the first candidate (measured mode only tunes CU; saves the fee-change re-simulation); (4) `priority_fee_percentile_bps` default unified to 9_000 (p90) across config/estimator/.env (tip-floor target remains p75 per Jito policy); (5) legacy per-CU path deleted end-to-end — helpers (`estimate_priority_fee`, `priority_fee_total_lamports`, `nearest_rank_percentile`), the `PriorityFeeSource` trait/module, `RpcPriorityFeeSource` transport impl, bootstrap wiring, and the vestigial samples plumbing (`priority_fee_samples` through `PreparedLoop`/reprice sites) all removed; the estimator-or-flat-fallback resolution is the only path. V1 min/cap validation simplified. Local `.env` discovery loosened for shadow measurement: `MAX_SLOT_SKEW` 0 → 25, bin-array takes 16 → 64, CLMM tick arrays/quote 16 → 32 (execution safety gates unchanged).
- **Verification:** workspace tests 1065 passed / 0 failed; clippy `-D warnings` clean (arb-executor/arb-strategy/arb-config/arb-tx/arb-errors/bot, all targets); fmt clean; Devnet shadow `--once` clean (512-loop mainnet funnel: best gross −9 raw → net −5,009 with the waterfall; preselection bound shows the 25,000 V1 fallback). Geyser feature build requires a Linux C toolchain for protobuf-src autotools (fails on Windows without msys gcc) — Docker (`rust:1-bookworm`, repo `Dockerfile`) used for the Linux build.

### Changed — 2026-12-22 (deduction audit vs live market; tip-floor percentile)

- **Live-market deduction audit:** matched scan1/scan3 cost models against live Jito tip-floor percentiles, `getRecentPrioritizationFees` distributions, Solana's fee-structure docs (5,000 lamports/signature), and Kamino's pinned flash-fee source. Base fee, flash fee (U68F60, min-1 floor, disabled sentinel), and priority-fee conversion all MATCH. Recorded modeling caveat: floor-percentile priority estimates rank well but understate competitive fees under congestion (bundle mode mitigates via tip-decided inclusion). See audit addendum.
- **Tip-floor poller now floors at max(p50, p75)** of landed tips (p50 collapses to the 1,000-lamport protocol minimum in quiet windows; live p75 was 1,444 lamports at audit time). The profit-share ceiling in `clamp_tip_to_floor` still prevents over-tipping.

### Changed — 2026-12-22 (Jito unification, lamport numeraire, fast-math pass)

- **Jito dispatch races regions in parallel:** `JitoBundleDispatcher` now submits to the primary and all fallback Block Engine regions concurrently (identical signed txs => identical bundle id, deduped by Jito; first success wins) instead of sequential failover burning a full timeout per dead region. Per-endpoint rate limiting retained.
- **Bundle->RPC same-signature fallback:** on bundle dispatch error the executor submits the identical signed wire via direct RPC (same signature cannot double-execute; journal intent recorded once). In-tx tipping (never standalone), tip-floor clamping, dynamic profit-share convergence, anti-spam priority ceiling, `jitodontfront`, and BAM DBI routing for >1,232-byte V1 wires are retained.
- **Single accounting currency (lamports):** `convert_loan_raw_to_lamports` (conservative floor) + `net/gross_profit_lamports` on both plan types; scanner evaluations and report items now carry `profit_lamports`, `gross_profit_lamports`, `accounting_currency: "lamports"` (null when unvalued). Quote math stays in raw mint units.
- **Fast functions / dead code:** Stable lookup-table brackets are now allocation-free binary searches over accessors (was up to 3 x 50k-element Vec allocations per quote; dead helpers deleted); DLMM Pro `pow_q64` dead bit-tracking removed; scanner `quote_rejection_reason` is now a test-only delegate (production uses the canonical classifier directly). Clippy `-D warnings` clean across arb-errors/arb-strategy/arb-executor/arb-raydium-stable/bot.
- **Mainnet scan3 (tiered discovery validation):** bin-array rejects 32 -> 6, 2-hop routes 12 -> 136 of 200, first gross-positive priced route (+405 raw, loan 687,616; net -5,559 after costs), watchdog terminated cleanly (exit 0).

### Changed — 2026-12-22 (inventory hygiene tiering + scanner watchdog)

- **Tiered candidate merge (`scan_multi/candidates.rs`):** cycles whose pools all carry a positive liquidity rank are now picked first (round-robin across reserves); rank-0 dormant cycles only fill leftover budget. Targeted-inventory evidence: 61% of DLMM pools (3,029/4,999) and 43% of DAMM v2 pools carry rank 0, and scan2 spent 91 quote evaluations on 8 dead DLMM pools whose active bin arrays sit outside even a 32-array take window. Dormant pools remain discoverable when budget remains.
- **Scanner frozen-feed watchdog (`scan_multi/run.rs`):** the watch loop's drain phase now has a hard wall-clock cap (`deadline + 300s`). A stalled provider stream (observed in scan2: slot/account counters frozen while shards reported healthy) previously kept the loop alive indefinitely via the queue-nonempty clause; bounded measurements now always terminate and report what they have.

### Changed — 2026-12-22 (unified opportunity-rejection taxonomy + trace)

- **Canonical rejection taxonomy (`arb-errors`):** new `RejectionStage` (discovery, marginal_screen, snapshot_state, quote, sizing, economics, risk, simulation, submission), `ClassifiedRejection`, `RiskRejection::stage()/canonical_code()/classify()` (total over all variants), and `classify_rejection_text()` porting the scanner substring rules into the shared crate with new rules for bin-array coverage, missing initialized ticks, Kamino valuation misses, marginal flash-fee coverage, and no-positive-size outcomes. The scanner's `quote_rejection_reason` now delegates to it (historical codes/tests preserved) and quote-rejected evaluations emit `rejection_stage` alongside `rejection_code`. Bot engine and scanner now share one explanation vocabulary; full trace in the audit addendum.
- **Mainnet trace findings (no accounting defect):** scan1 (200 routes) gross-positive 0/119 priced (max gross -2 raw); scan2 partial (431 routes, fixed ordering) marginal-screen rejects 144, economics 130, quote 95 (91 dead DLMM pools outside bin-array take), gross-positive 2 micro-edges that still net -3,791 after costs. Negatives reproduce from marginal product <= 1 after embedded DEX fees; see audit addendum.

### Added — 2026-12-22 (Raydium Stable adapter + scanner discovery ordering)

- **New crate `arb-raydium-stable`:** Stable AMM (`5quBtoiQ…`) V5 `AmmInfo` (1232 B) and `ModelDataInfo` (50,000-entry lookup table) decoding — both layouts verified byte-for-byte against the live USDT/USDC pool `2EXiumdi…` (fees 2/10000 swap, 12/100 pnl; multiplier 10^7; 49,999 valid sorted elements); exact-in quotes ported from the official SDK calculator (`getDyByDxBaseIn`/`getDxByDyBaseIn`, binary-search brackets + linear interpolation) in checked integer arithmetic, classified `UNVERIFIED_INTEGER` until an on-chain simulation differential pins the rounding (engine simulation gate still applies); gross fee `ceil(in * 2/10000)` on input with floor protocol split as diagnostic allocation; `SwapBaseIn` tag-9 builder emitting the post-2026-06-22 9-account layout with authority-bump/nonce parity. Classic-SPL only; unsorted tables and out-of-range targets reject.
- **Scanner discovery ordering (`scan_multi/candidates.rs`):** pools are now inserted into the route graph in descending executable-liquidity rank (deterministic regardless of inventory file grouping), and two-hop cycles are enumerated before deeper DFS paths within each reserve's budget — same-pair two-pool loops (the structure behind the verified Devnet edge) no longer starve behind early-pool depth-first branches. Exact quotes remain the profitability authority.

### Added — 2026-12-22 (Raydium AMM v4 adapter, all-adapters stream)

- **New crate `arb-raydium-amm-v4`:** legacy Raydium AMM v4 (`675kPX9M…`) 752-byte `AmmInfo` decoding (fees, `need_take_pnl_*`, open time, vaults/mints), exact-in quotes ported from pinned `raydium-io/raydium-amm` master (`process_swap_base_in_v2` + `Calculator::calc_total_without_take_pnl_no_orderbook` + `swap_token_amount_base_in`): reserves net of accrued PnL, gross fee `ceil(in * swap_fee_num/den)`, floor constant-product output, protocol share `floor(fee * pnl_num/pnl_den)` as diagnostic allocation (88% LP / 12% protocol of the fee, no fund share), classic-SPL-only mints, status/open-time gating; `SwapBaseInV2` (tag 16) 8-account builder with authority-bump/nonce parity and the standard digest guard. Wired into the mainnet `MultiDexRouter` (8 adapters) and scanner `Raydium-AMMv4` classification. Validated both directions against an independent Python port. Full contract in the audit addendum.

### Added — 2026-12-22 (DLMM Pro adapter, all-adapters stream)

- **New crate `arb-meteora-dlmm-pro`:** DLMM Pro (`dPro1D5w…`) Pool header (640 B) + extension tails, `TickArray` (160 B/base tick), and `TickArrayBitmapExtension` decoding; tick-walk exact-in quotes ported from pinned `MeteoraAg/dlmm-pro-sdk@908b1d8` commons (`quote.rs` traversal, tick step math incl. in-tick limit-order fills, curve/tick math with upstream constants verified mechanically against the pinned source, base-fee schedulers, dynamic-fee pre-swap update, bitmap/extension traversal, Token-2022 transfer-fee exclusion); 17-fixed-account `swap` builder with remaining tick arrays in traversal order and the standard digest-parity guard. Local port instead of the commons git dependency because pinned commons targets Anchor 1.0.2 / Solana 3.x–4.x, conflicting with this workspace's Solana 2.x stack (same precedent as DAMM v2 / Raydium CLMM local ports). Transfer-hook mints and quotes that cannot fully consume the input reject fail-closed. Validated both directions against an independent from-spec Python port (fix: 10,000 in → 9,974 out, gross fee 25 = mm 23 + protocol 2). Wired into the mainnet `MultiDexRouter` (7 adapters) and scanner `DLMM-Pro` interning/classification; inventory fetching for DLMM Pro pools is a follow-up. Full I/O contract: `docs/audit/KNOWLEDGE-FUNCTION-IO-AUDIT-2026-12-22.md` addendum.

### Verified — 2026-12-22 (Devnet measurement on current branch)

- **Historical Devnet proof independently re-fetched** from devnet RPC and recomputed: Dec-2026 arb tx realized net +2,958,935 lamports exactly as reported (closes the V-008 evidence downgrade; see `KNOWN_ISSUES.md`).
- **Broad Devnet scanner measurement** (31,513 pools discovered, 50 routes exact-evaluated, 90s watch): 0 positive candidates; best route gross −12 raw with modeled net −5,005,012 lamports at the 5,000,000 priority-fee model. Devnet synthetic pools carry no broad edge.
- **Targeted current-branch Devnet proof:** the known DLMM↔DLMM loop via Kamino reserve `5jKCbP…` simulated at +1,826,966 modeled net, then one bounded Canary devnet submission landed finalized (`2pKTr7jL…BQAmr`, slot 535869038, CU 127,488, fee 5,000) with independently recomputed realized net **+1,996,517 lamports** (1-lamport deviation from modeled). Mainnet gates unchanged: Shadow soak + human authorization still required.

### Added — 2026-12-22 (all-adapters execution stream, gates G0–G3 first slice)

- **New crate `arb-meteora-damm-v1`:** DAMM v1 (legacy Dynamic AMM) Pool/Vault decoding and constant-product exact-in quotes ported from pinned `MeteoraAg/damm-v1-sdk@5386170f` (`dynamic-amm-quote::compute_quote`, fee with one-unit minimum, Dynamic Vault share/locked-profit conversions, spl-token-swap fair-ceiling curve), plus the 15-account IDL `swap` instruction builder with the standard quote-digest parity guard. Stable-curve pools, non-zero partner-fee pools, and Token-2022 mints reject fail-closed (documented in the crate). Wired into the mainnet `MultiDexRouter` (6 adapters; absent on Devnet like DAMM v2) and scanner `DAMM-V1` dex interning/classification. Full I/O contract: `docs/audit/KNOWLEDGE-FUNCTION-IO-AUDIT-2026-12-22.md` addendum.
- **O-001 fixed (S1):** `sendTransaction` is single-attempt in `arb-provider` failover — after any network attempt the outcome is final and never blind-retried on another endpoint; `apps/bot` submitter's direct `call_url` fallback removed. Ambiguous failures reconcile by signature via the pre-dispatch durable journal. Regression tests on both layers.

### Changed — 2026-12-22 (PR #121 unified HFT audit & main merge hardening)

- **Main merge & protocol parity:** cleanly merged `origin/main` (`ecd9922`, including #133 live Clock sysvar alignment, `AccountStore` uncertainty retention, Pump `FeeConfig` live state, DLMM `consumed_input == requested_input`, Raydium CLMM legacy seed index & dynamic fee parity, Orca license removal, and bounded Devnet smoke `SCAN_MAX_ROUTE_CANDIDATES=50`).
- **Closed-loop fail-closed protocol fixes (`#122`):** `arb-damm-v2::fees_on_input` returns `ArbResult<bool>` failing closed on unknown `collect_fee_mode`; `arb-kamino-klend::flash_loan_terms` checks `get_extension_types()` before decoding `TransferFeeConfig` with unit test `kamino_undecodable_token_2022_transfer_fee_config_fails_closed`; `arb-raydium::transfer_fee` regression-tests truncated `TransferFeeConfig` TLV rejection.
- **Hotpath scanner hardening (`#123` + audit):** removed synchronous HTTP `getRecentPrioritizationFees` polling from `apps/bot/src/scanner/scan_multi/pricing.rs` (`PriorityFeeQuote` uses configured override or conservative CU-price cap); removed stale production `RouteDependencyCache` while retaining O(1) `VecDeque` FIFO eviction tests; preserved `SharedRpcClientCache` O(1) `VecDeque` eviction, stable `rejection_code`, and `discovery_funnel` metrics.
- **Cycle & reconciliation resilience (`apps/bot/src/cycle.rs`, `apps/bot/src/pending.rs`):** aligned multi-hop `is_fatal_state_error` handling with 2-leg recovery (`mark_uncertain_external` + `Ok(true)` snapshot rebuild instead of latching `kill_switch` on transient state gaps); restored dirty-loop marking on batch ATA check failure and `reconcile_once` rebuild; skipped empty `tracked_keys` reconciliation and guarded `set_live_feed_active` on feed health; avoided double-incrementing `multi_hop_cycle_count` on HTTP hydration retry.

### Changed — 2026-12-21 (scanner reliability: FIFO cache eviction, stable rejection codes, discovery funnel fields)

- **Route dependency cache (`apps/bot/src/scanner/scan_multi/evaluation.rs`):** replaced the O(n) LRU victim scan with O(1) FIFO eviction; insertion order is tracked explicitly in a `VecDeque` (a `HashMap`'s iteration order is not insertion order). Cache hits (existing key update) do not reorder entries. Regression tests `fifo_eviction_uses_explicit_insertion_order_not_hash_iteration` and `updating_an_existing_key_does_not_duplicate_fifo_nodes`.
- **Shared RPC client cache (`apps/bot/src/scanner/scan_multi/snapshot.rs`):** the bounded cache now evicts the oldest entry (one entry) instead of clearing the whole cache; existing reuse tests remain.
- **Stable rejection codes:** `quote_rejected` evaluations keep the verbose `reason` and add a `rejection_code` (`token_transfer_hook`, `token_transfer_fee`, `flash_loan_disabled`, `unsupported_fee_model`, `marginal_spread`, `inactive_pool`, `stale_or_incoherent_state`, `insufficient_liquidity`, or `unclassified`). Report classification prefers `rejection_code`.
- **Discovery funnel:** `discovery_funnel_counts` now reports `discovered`, `schedulable`, `hydrated` (null until a dedicated counter exists), `queued`, `in_flight`, `evaluated`, `quoted`, `cost_complete`, `positive`, `rejected`, `deferred` alongside the existing status counts.
- **Loop sizing bounds (`crates/arb-executor/src/loop_eval.rs`, `engine.rs`):** sizing bounds now resolve the oracle quote first and pass `raw_per_lamport` into `resolve_sizing_bounds`; multi-hop sizing bounds require the fresh loan-mint valuation.
- **Hourly loss limit (`crates/arb-strategy/src/risk.rs`, `crates/arb-errors/src/lib.rs`):** `RiskLimits` gains `max_hourly_loss_lamports` with a rolling trailing-hour net-loss window (`HOURLY_LOSS_WINDOW_MS`), and `RiskRejection::HourlyLossLimit` was added.
- **Cross-mint notional ceiling (`crates/arb-config`, `crates/arb-executor`, `apps/bot/src/scanner/scan_multi`):** `MAX_NOTIONAL_LAMPORTS` is converted to each loan mint's raw units with the fresh `raw_per_lamport` ratio and floor rounding. The effective borrow bound is the minimum of this value, the mint-specific raw cap, and live Kamino liquidity. A missing valuation rejects finite normalized caps; live Mainnet config requires a finite normalized cap.
- **Risk-ledger clock/recovery hardening (`crates/arb-strategy/src/risk.rs`, `apps/bot/src/bootstrap.rs`):** daily loss cannot be reset by a backwards UTC clock transition; rolling PnL/trade pruning handles non-monotonic record arrival; day-loss, hourly-loss and trade-rate checks share one lock snapshot. Bootstrap anchors restoration to the newer of local time and the latest finalized settlement so a clock rollback across midnight does not discard the active day's PnL.
- **Runtime configuration and read-only Mainnet scanner:** aligned `.env.example` with the normalized 8-SOL cap, 10,000-lamport net floor, daily/hourly stops and route budgets. The PowerShell scanner imports the local dotenv file without printing values and refuses non-Mainnet or live-capable configuration.

### Changed — 2026-12-21 (route venue wiring: Pump)

- **Scanner route graph venue wiring:** `build_global_candidates` maps `"Pump"` → `PoolMechanism::ConstantProduct`, and `intern_dex` / `intern_inventory_dex` preserve `"Pump"` instead of collapsing it to `"Unknown"`. (Orca remains disabled pending written license permission.)


### Changed — 2026-12-21 (Full-cycle net sizing, mainnet rescan, merge hardening)
- **Multi-hop sizing:** `optimize_multi_hop_loan_amount_scored` uses the adaptive exact-quote budget (up to 512 points) when `max_candidates == 0` and a neighbor climb after golden-section refinement so the selected loan is the integer full-cycle net peak. Regression test `two_pool_sizing_maximizes_cycle_net_not_first_swap_output` covers the first-swap-output versus full-cycle-net distinction.
- **Mainnet measurement:** read-only segment, focused CU probe, and non-DAMM scanner rescan after the sizing fix found no positive two-pool route (best net `-292` raw, negative even before modeled costs); no transaction was signed or submitted. See `docs/reports/MAINNET-CYCLE-NET-RESCAN-2026-12-21.md`.
- **Discovery cluster scope:** inventory snapshots now carry `coverage.cluster`; bot bootstrap, scanner export, and tests reject cross-cluster inventory files (merged from `origin/main` #114).
- **Math hardening:** `arb_math::U512` sqrt midpoint uses checked `div_ceil_2` instead of panicking on overflow.

> Production principal selection uses the analytical curve solver described below. Older Bellman/grid-search entries further down the changelog document the former implementation and remain for historical context.

### Added / Changed — 2026-12-16 (Cycle optimization, live Telegram prices, ADR-0005/0006 & VPS CI/CD)
- **Hot-path cycle optimization (`apps/bot/src/cycle.rs`)**: Consolidated `/prices` dashboard refreshes from four calls per cycle down to a single slot-cached refresh after execution and multi-hop stages; removed redundant `quote_exact_in` probes from rejected loops; added zero/non-finite divisor and pool-pair consistency guards in `compute_loop_prices` / `live_loop_market_context`; extracted shared alert and saturating metric helpers.
- **Telegram live market context & Arabic explanations (`apps/bot/src/telegram_format.rs`, `apps/bot/src/telegram.rs`)**: Added `/prices`, live pool price & spread formatting with mint decimals, zero-borrow formatting fixes so rejected opportunities never render `0.000000` misleadingly, and interactive dashboard controls.
- **Consensus-clock oracle & bounded exact principal sizing (`docs/adr/0005-consensus-clock-kamino-reserve-valuation.md`, `docs/adr/0006-bounded-exact-quote-principal-sizing.md`)**: Selected the freshest consensus-time Kamino reserve valuation and bounded exact-quote principal sizing across DEX/strategy/executor crates.
- **Deployment & Hygiene (`.github/workflows/deploy-vps.yml`, `crates/arb-raydium`, `apps/bot/src/scanner/scan_multi/cu_probe.rs`)**: Enabled automatic `main` deployment gated by `VPS_DEPLOY_ENABLED == 'true'`, cleaned up Clippy strict lints, and synced `docs/10-bot-operations.md`.

- Replaced production two-pool and multi-hop loan-amount candidate searches with piecewise analytical curve composition and a direct derivative solve. Added exact rational arithmetic, explicit CLMM/DLMM segment boundaries, Kamino liquidity/fee constraints, and bounded Jito profit-share regimes. Unsupported or insufficiently hydrated pool models fail closed; the selected size is quoted once and remains subject to final fee, risk, and simulation gates. See docs/12-analytical-dynamic-loan-sizing.md.
- **All route selection and CU diagnostics:** route ranking and the read-only cu_probe now use the same closed-form analytical solver and one exact selected-size quote per route. Production code no longer calls the bounded amount-grid optimizer; the old API remains compatibility/test-only.

### Fixed — 2026-12-15 (measured-CU priority fee preflight)
- **Two-pool and multi-hop execution:** in `Measured` CU mode, do not charge the configured 1.4M-CU ceiling fee during initial sizing and reject an otherwise viable route before measurement. The bounded preflight uses base fee + modeled tip, measures the composed route, and derives the final absolute V1 priority fee from the measured CU limit and retained route-scoped RPC samples.
- **Final admission:** reprice the external-fee ledger, re-check the configured net-profit floor and risk gate, recompute closing min-out floors, then rebuild and simulate the exact final-fee message whenever the priority fee changes. No signer/submission path is reached on a failed final gate. `Fixed` CU mode retains its fee-before-composition behavior.
- **Regression coverage:** 2.8M-lamport ceiling versus 790k-lamport measured fee at 395k CU; zero/empty sample distinction; multi-hop fee-ledger idempotence.

### Added - 2026-12-15 (confirmed transaction cost audit)
- **V1-only transaction path:** removed the Legacy/V0/ALT transaction builder, selector and fallback API; `arb-tx` now exposes only the V1 sealer. Jito dispatch and finalized reconciliation reject non-V1 envelopes/metadata, and the compatibility workflow tests V1 limits and rejection behavior only.
- **Expected-cost snapshot:** persist the per-component FeeLedger, CU limit,
  and simulation CU observation with the pre-dispatch journal entry; these
  survive WAL replay/restart.
- **Finalized actuals:** reconcile v1 transaction base/priority fee, CU limit,
  consumed CU, costUnits, configured Jito transfers, and ATA-rent movement;
  persist per-component deviations alongside realized PnL.
- **Wallet-wide token deltas:** reconcile actual pre/post token balances across
  every wallet-owned token account, grouped by mint and token program. Account
  creation/closure is represented as a zero-to-balance or balance-to-zero
  movement, and the evidence is persisted with the realized cost audit.
  This records observed asset movements; it does not guess protocol fee shares.
- **Validation:** the focused reconciliation + ledger source harness passes 13/13 tests; `cargo fmt` and `git diff --check` pass. The full `bot` crate suite has not yet been rerun after the latest V1 fixture corrections; CI is the integration gate.
- **Unknown stays unknown:** V1 RPC responses without an explicit
  measurement retain None; the audit does not infer a zero priority fee or
  zero CU usage. `simulateTransaction` rejects missing `unitsConsumed`.
- **Evidence:** bot 57 tests, config 38, strategy 99, executor 41 (one manual
  benchmark ignored); targeted all-target Clippy passed with -D warnings.
  This verifies the instrumentation, not repeated live fee reconciliation.
- **Remaining:** protocol-specific actual pool/protocol/loan/Token-2022 fee
  decoding, repeated confirmed-transaction samples, and Testnet Jito landing
  probability remain open under T2.3.


### Added — 2026-12-15 (isolated Testnet diagnostics)
- **Cluster config:** added `Cluster::Testnet` with dedicated
  `TESTNET_RPC_HTTP_URL` / `TESTNET_WS_URL` endpoints and separate
  Testnet Jito Block Engine URL/fallback variables. Mainnet RPC, WS, signer,
  and Jito environment values are ignored on Testnet.
- **Read-only guard:** Testnet config is forced to ReadOnly with signer,
  live-submit, Jito bundles, DBI credentials, and wallet key material
  disabled; config validation rejects programmatic attempts to enable them.
- **Jito probe:** added `--probe-jito`, restricted to Testnet, which calls
  only `getTipAccounts` and exits before inventory/bootstrap. Testnet DEX
  adapter construction fails closed until program deployments are verified.
- **Tests:** Testnet isolation and policy tests pass (`arb-config` 38 tests;
  `bot` 53 tests); targeted Clippy across bot/config/strategy/executor passes
  with `-D warnings`.
- **Connectivity:** live read-only probe confirmed Testnet `getEpochInfo`
  health and Jito `getTipAccounts` returned 8 accounts. No bundle or
  transaction was signed/submitted; this does not measure landing probability.

### Fixed — 2026-12-15 (Devnet Shadow smoke runs the engine)
- **Workflow:** replaced the RPC-only `--probe-rpc` command with a single
  `--once` Shadow engine cycle in the protected `devnet` environment.
- **Safety gates:** the job pins `SOLANA_CLUSTER=devnet`,
  `APP_MODE=shadow` + `CONFIG_PROFILE=shadow`, disables the signer,
  live submission, and Jito bundles, and fails closed if the public
  `DEVNET_WALLET_PUBKEY` environment variable is missing.
- **Evidence boundary:** this is a read-only Shadow simulation, not a
  confirmed-transaction fee sample. T2.3 remains open for repeated
  per-component predicted-vs-actual reconciliation and separate Jito
  Testnet landing-probability observations.

### Added — 2026-12-14 (multi-hop EV scoring and startup Jito verification)
- **Multi-hop sizing:** added a scored sizing API that ranks candidates by
  fee-bucketed expected value (EV), with net profit as the tie-breaker. The
  tip-convergence wrapper passes the currently modeled tip into the scorer so
  dynamic-tip repricing does not subtract the same tip twice. Existing max-net
  APIs remain available for compatibility.
- **Multi-hop route selection:** route probes now include resolved priority
  fees and candidate dynamic Jito tips in the EV score. Positive net profit
  and the existing RiskGate remain the admission criteria; EV is ranking only.
- **Jito startup safety:** getTipAccounts allowlist verification now runs
  before the first execution cycle when bundles are enabled; the existing
  configurable periodic verification remains active.
- **Regression coverage:** added scored 3-hop sizing tests for EV-aware loan
  sizing, strict post-tip profitability, and single-subtraction of the modeled
  tip during convergence. Local validation: `arb-strategy` lib 97 passed;
  `arb-executor` lib 40 passed / 1 benchmark ignored; targeted Clippy passed
  with `-D warnings`.

### Fixed — 2026-12-14 (multi-hop dynamic tip now re-sizes the loan, fail-closed)
- **Engine (`run_once_multi_hop`):** the loan amount was previously sized with
  tip-free costs and only re-evaluated at the same amount after the Jito tip
  was priced, so the submitted size was optimal for costs the auction would
  not charge. New `arb_strategy::graph::converge_multi_hop_tip_with_sizing`
  re-sizes under tip-inclusive costs until the tip implied by the plan's gross
  profit equals the modeled tip (bounded passes, non-convergence fails closed,
  final plan re-evaluated under final costs). `CycleReport` still carries the
  last sizing pass's `candidates_evaluated`/`candidates_infeasible`.
- **Tests:** mock-adapter unit tests (unit scope only; live execution keeps
  real adapters and on-chain accounts): tip-consistency invariants on the
  profitable 1.21x triangle and fail-closed rejection of an oscillating tip
  policy. Workspace: 626 passed, 0 failed.

### Added — 2026-12-14 (multi-hop scanner simulation closes the L-001 gap)
- **Simulation (`scan_multi::simulation`):** New `simulate_multi_hop_plan`
  composes and seals the exact N-hop (3..=6) transaction the live engine's
  multi-hop stage submits: engine-identical per-hop min-out floors
  (`TxExecutionLimits::multi_hop_min_outputs`), intermediate ATAs, V1 sealing,
  and the same pooled-RPC `simulateTransaction` transport as 2-hop sims.
- **Prerequisites:** `ensure_multi_hop_simulation_prerequisites` derives and
  verifies payer + loan ATA + every intermediate ATA (canonical ATA PDA,
  engine-identical derivation pinned by regression test); missing accounts
  fail closed with an explicit reason instead of a bogus RPC failure.
- **Account derivation:** `multi_hop_token_accounts` mirrors the engine's
  `build_multi_hop_accounts` (loan ATA + one ATA per non-closing hop output
  mint, hop order preserved); tested against the canonical ATA PDA and for
  fail-closed missing-snapshot rejection (2 new tests; workspace 624 passed).
- **Status classification:** removed the stale
  `positive_quote_multi_hop_executor_not_ready` gate — >2-hop candidates now
  flow into real simulation exactly like 2-hop ones;
  `route_executable_by_current_composer` now reports the composer's actual
  2..=6-hop support.

### Fixed — 2026-12-14 (Phase-Zero re-verification session)
- **Fixed:** Garbled interior-whitespace run in the
  `SCAN_JITO_TIP_LAMPORTS` + `JITO_BUNDLE_ENABLED=false` rejection message
  (`apps/bot/src/scanner/scan_multi/pricing.rs`); logic unchanged, existing
  Jito policy tests cover the path.
- **Docs:** Regenerated the Phase-Zero deliverable set as verified evidence:
  `ENGINEERING_BASELINE.md` (git/toolchain/test baseline: 622 tests green,
  fmt/clippy clean), `MODULE_INVENTORY.md` (crate ownership + dependency
  direction), `KNOWN_ISSUES.md` (fresh audit findings F-001 and verified-clean
  list for the direct-to-main commits `9dc6ceb`/`7cc611d`),
  `EXECUTION_PATH.md` (canonical engine + scanner pipelines),
  `PERFORMANCE_BASELINE.md` (measured vs inherited vs unmeasured).

### Fixed — 2026-12-12 (multi-DEX opportunity coverage and sizing)
- **Candidate selection:** Replace lexicographic-prefix exact quoting with round-robin directional DEX-pair selection and bottleneck-liquidity prioritization; reports explicitly state this is not a marginal-spread or profitability score.
- **Loan bounds:** Apply configured MIN_LOAN_AMOUNT from the environment or CONFIG_PATH to scanner sizing and CU probes; reject values below Kamino's two-raw-unit floor or above current reserve liquidity.
- **Inventory coverage:** Default the bootstrap to full pagination and persist per-source page counts/completeness for DLMM, DAMM v2, and Raydium; bounded or unavailable sources are visible as incomplete.
- **Bellman sizing:** Evaluate the full candidate union when it fits the budget; otherwise retain stratified depth-boundary neighbours and sample the remaining candidate domain. Preserve the bounded 128-input/128-state defaults to avoid increasing scanner latency without measurement.
- **Tests:** Add exact-route fairness, bottleneck-liquidity ranking, configured minimum-loan, and Bellman candidate-budget regression coverage.

### Fixed ? 2026-12-12 (multi-DEX scanner live cost and latency)
- **WebSocket evidence:** Classify actual account notifications into pool state, SPL/Token-2022 vault, Meteora BinArray, Raydium CLMM TickArray, and other dependencies; report both notification totals and unique updated accounts.
- **Priority fee:** Estimate a route fee from getRecentPrioritizationFees, percentile and compute-unit limit, with a capped configured CU-price fallback and a short cache for provider failures.
- **Jito:** Use the configured bundle-enabled/profit-share policy, enforce the bundle tip floor/cap, and re-run Bellman sizing until the modeled dynamic tip converges or the candidate remains incomplete.
- **Valuation:** Test SOL-to-USDC raw-unit scaling and allow a conservative route-WSOL valuation fallback when Kamino reserve prices are stale and WSOL is the route bridge.
- **Latency:** Reuse the first coherent snapshot when the final dependency closure is unchanged; add Bellman candidate/state budgets and fair round-robin dirty-route scheduling.
- **Tests:** Add account-role classification and six-decimal USDC valuation regression coverage.


### Fixed — 2026-12-12 (multi-DEX scanner slot provenance)
- **Scanner telemetry:** Separate coherent HTTP quote snapshot slots from last observed per-pool WebSocket update slots. Missing WebSocket updates remain `null`/`unknown` instead of being reported as a slot mismatch; disconnects clear pre-gap pool update slots.
- **Subscription coverage:** Report acknowledged per-route dependency subscription coverage separately from actual pool account notifications, keep dependency closures current after quote reevaluation, and count subscriptions added during inventory rescan.
- **Observability:** Split WebSocket notifications into Clock, pool state, vault, DLMM BinArray, Raydium TickArray and other dependencies so Clock heartbeats cannot be misread as pool updates.
- **Tests:** Cover unknown, matching, and differing WebSocket pool-slot comparisons, and verify Clock notifications are classified separately.
- **Devnet smoke:** The Windows PowerShell smoke script now enables the existing vendored-OpenSSL feature automatically on Windows; Linux invocation remains unchanged.

### Changed — 2026-12-07 (Documentation consolidation)
- **Docs:** Single entry point [`docs/DOCUMENTATION.md`](docs/DOCUMENTATION.md). December audit bundle moved to [`docs/audit/`](docs/audit/README.md). Arabic guide: [`docs/guides/dalil-ar.md`](docs/guides/dalil-ar.md). Superseded root audits and old reports archived under [`docs/archive/`](docs/archive/README.md). Root [`dalil.md`](dalil.md) is a redirect only.

### Added
- Workflow demonstration: git push triggers VPS deployment pipeline

### Added — 2026-12-06 (Phase 1 settlement edge tests, T1.6 + T1.7)
- **Tests (`arb-strategy::costs`)**: failed-tx settles fees only with zero residual (multi-sig base fee 3×5000), zero-tip omits the `expense:jito_tip` posting, ATA rent opening/refund both balance, and a Token-2022 ceiling/cap sweep against on-chain `get_transfer_fee` semantics (A6).
- **Tests (`arb-tx`)**: exact base fee for 3 required signers and for a secp256k1 precompile carrying 3 embedded signatures (payer + 3 → 20 000 lamports).
- **Tests (`arb-kamino-klend`)**: A7 loan-fee parity — exact origination fee (round-half-away, min 1 unit) exceeds the sizing estimate `amount × sf / 2^60` by at most 1 unit across a rate/amount sweep.
- **Docs**: `docs/ARCHITECTURE.md` §3.3 now documents the implemented settlement semantics (zero-sum identity, fees-only failures, ATA rent, Token-2022 ceiling, loan-fee parity); `API_DOCS.md` error-code catalog re-verified against `arb-errors` enums.

### Changed — 2026-12-06 (Phase 0 signer hardening, T0.3 partial)
- **Security**: Removed the `ALLOW_FILE_KEYPAIR_MAINNET` escape hatch — `SIGNER_BACKEND=file` is now rejected outright in mainnet-beta live `production` mode. Disk keypairs remain available for devnet/local runs only. `file` → `env` migration guidance updated in `.env.example` and `docs/security/branch-protection-and-secrets.md`.
- Added T0.10 to `docs/TASKS.md`: external KMS/HSM signer backend (`SIGNER_BACKEND=kms`), pending the OD decision on provider selection.

### Fixed — 2026-12-06 (CI supply-chain audit)
- **CI**: Added `checks: write` permission to the `supply-chain-audit` job in `.github/workflows/rust.yml` — `rustsec/audit-check` was failing with `Resource not accessible by integration` when creating its check run.
- **Supply-chain**: 12 `cargo-audit` vulnerabilities are all in transitive dependencies of `solana-sdk`/`solana-client` 2.3 (curve25519-dalek 3.2.0/4.1.3, ed25519-dalek 1.0.1, rustls 0.21.12, rustls-webpki 0.101.7, webpki-roots 0.24/0.25). `cargo update` to the latest 2.3.x confirmed no patched version exists within semver. Added documented, task-linked ignores in `.cargo/audit.toml` + `deny.toml` (rationale: AVX-512 backend not enabled, workspace's own clients already on patched versions) and tracked the real fix as **T0.9** — migration to the versioned solana split crates — in `docs/TASKS.md`.

### Added & Verified — 2026-12-06 (Institutional hardening + Devnet end-to-end proof)
- **Security & CI**: Removed `.github/workflows/antigravity-agent.yml`; hardened `.github/workflows/rust.yml` and `devnet-smoke.yml` (`contents: read`, `gitleaks`, `cargo-audit`, `cargo-deny`); added `deny.toml`, `.gitleaks.toml`, `.pre-commit-config.yaml`, `/secrets/` + `*_keypair.json` in `.gitignore`, `SignerPolicy`, `EnvKeypair`, and `KILL_SWITCH_FILE` / CLI kill-switch commands.
- **Config & Endpoint Isolation**: Completed strict env governance (`CONFIG_DUMP`, `CONFIG_STRICT`, `CONFIG_PROFILE`, `UNLIMITED_CAP`) in `crates/arb-config/src/{env.rs,validate.rs}`; isolated `Cluster::Devnet` endpoints (`DEVNET_RPC_HTTP_URL`, `DEVNET_WS_URL`, `SOLANA_DEVNET_RPC_URL`, `SHYFT_DEVNET_RPC_URL`) from mainnet env vars; updated `.env.example` completely.
- **Accounting, Oracle & Tx**: Added `crates/arb-strategy/src/costs.rs` (`PriceOracle`, freshness/confidence checks, Token-2022 ceiling fees, double-entry zero-sum verification), `PoolExposureLedger`, signature precompile fee accounting + `jitodontfront` in `arb-tx`, `ComputeUnitLimitMode::Measured` two-pass simulation in `arb-executor`, WAL-backed `SubmissionJournal` v4 & `RealizedPnlLedger` v2 in `apps/bot`, and simulation program-log error diagnostics in `apps/bot/src/transports.rs`.
- **Network & Continuity**: Added `PooledRpcTransport` (`crates/arb-provider/src/rpc_transport.rs`), `YellowstoneGrpcConfig` / `MultiSourceNormalizer` (`crates/arb-ingestion/src/yellowstone.rs`), explicit `FeedState` recovery (`Live`/`Degraded`/`Rebuilding`/`Halted`), parallel loop evaluation (`EVAL_PARALLELISM`), coherent evaluation refetch retry (`apps/bot/src/cycle.rs`), and bot-vs-scanner 100-case parity tests.
- **Documentation & On-Chain Proof**: Fixed BAMOS docs (`docs/16-boundary-aware-sizing.md`, `docs/reports/dalil.md`), added `docs/adr/0003-institutional-architecture.md`, `docs/runbooks/institutional-ops.md`, `docs/security/branch-protection-and-secrets.md`, and documented verified Devnet execution proof (`+2,958,935 lamports` realized net profit, tx `7Xj8vPGnBxoDw4DJaT1qqqhRFTs1r9wkVpmZ4w9wwDozs49ifmpJXpNHNBFP7CvzXa41ttpwhrmGg7wdajCyuNA`) in `docs/reports/DEVNET-EXECUTION-REPORT-2026-12-06.md`.

### Added — Phase 1 (Research & Plan)
- Canonical documentation OS under `docs/`:
  - `docs/PLAN.md` — master roadmap, phase ordering + gates, target crate layout.
  - `docs/REQUIREMENTS.md` — business analysis, roles, user stories, acceptance criteria (Given/When/Then), open decisions (OD-1..OD-7).
  - `docs/ARCHITECTURE.md` — C4 model (Context / Containers / Components) in Mermaid.
  - `docs/TASKS.md` — granular task tracker mapped to audit IDs (S/A/P/R/D/F/C/M/B).
  - `docs/DECISIONS.md` — ADR-0001..0011 with online-research justification.
  - `docs/API_DOCS.md` — interfaces, standardized result contract, config schema, error codes, metrics, logging contract.
  - `CHANGELOG.md` — this file.
- Research evidence recorded: Rust 2024 = 1.85.0 (Edition Guide); OWASP Secrets Management + Logging guidance.

### Added — 2026-12-06 (execution session: branch sync + Phase 1 + gates)
- Branch `main` synced to `origin/main` @ `f63c012` (5 commits: durable filesystem audit trail + rotating file logging, Knuth Algorithm D isqrt for U256, Raydium U256/U512 division perf).
- Merge conflicts in `apps/bot/src/bootstrap.rs` + `apps/bot/src/bot.rs` resolved by combining both sides (audit logger param + kill switch + discovered loops + discovery cache/eval parallelism).
- Canonical doc OS created/updated: `docs/PLAN.md`, `REQUIREMENTS.md`, `ARCHITECTURE.md`, `TASKS.md`, `DECISIONS.md`, `API_DOCS.md`, `CHANGELOG.md`; `README.md` doc map updated.
- Gates verified green: `cargo fmt --all -- --check` ✅, `cargo check --workspace --locked` ✅, `cargo test --workspace` ✅ (0 failures), `cargo clippy --workspace --all-targets -- -D warnings` ✅.
- Execution session continues: T1.3–T1.5 (accounting) verified implemented (double-entry journal + zero-sum; measured CU; expected-vs-actual deviation). Remaining: T1.6–T1.7, T2.x, T3.x, T4.x, T5.x, T6.x.

### Notes
- No new application source was written in Phase 1 (Plan-First Gate). Build-phase task execution has now started.
- No production/live infrastructure was touched (Destructive-Action Policy).
- `websearch` unavailable (HTTP 402); sources fetched directly. Re-verify volatile numerics (tips, CU) at implementation time.
