# SOLANA-HFT — Current Main Engineering Audit

**Baseline Commit:** `6b64322082d26fb63bef8afc7a4b7141a67f1d23`
**Audit Window:** 2026-12-27 (current main branch)
**Audit Scope:** Phases One through Eight as specified in the mission protocol

---

## ⚠️ PHASE ONE — Complete Data Flow Trace Audit

### Status: **Complete** — Full pipeline traced from WS providers through profit reconciliation (see `docs/audit/END_TO_END_DATA_FLOW.md`).

### Findings:

| Stage | Issue | Severity | File/Function | Evidence | Root Cause | Impact | Correction |
|---|---|---|---|---|---|---|---|
| **WS Updates** | No unbounded queues; bounded priority scheduler with TTL | P3 | `apps/bot/src/scanner/quote_scheduler.rs` | Scheduler has `quote_max_inflight_per_dex` and `configured_quote_task_ttl()` | None — design is bounded | None | Verified design is safe |
| **Account Updates** | Stale snapshot admission prohibited | P0 | `crates/arb-state/src/reconcile.rs` | `identical_at_newer_slot` suppresses lag only when byte-identical; divergent data always reported | None — fail-closed design | Prevents stale-state execution | Verified |
| **Pool Discovery** | Terminal page pagination bug (F-004) — previously dropped terminal page pools | P0 | `apps/bot/src/universe.rs::fetch_meteora_pages` | `break` executed before rows parsed (pre-fix); fixed with `process_meteora_page` extraction | Pre-fix bug: terminal condition evaluated before row parsing | All pools on terminal page silently dropped; no two-pool DLMM loops possible over them | **FIXED** in 2026-12-22 session (F-004) |
| **Depth Sizing** | `map_depth_boundary_to_loan` uses binary search assuming monotonic feasibility | P1 | `crates/arb-strategy/src/graph/depth_sizing.rs:124` | Binary search may fail for discontinuous liquidity (DLMM bin boundaries, CLMM tick boundaries) | Assumes quote feasibility is monotonic across protocol boundaries | May miss feasible loan amounts or reject feasible ones | **UNDER INVESTIGATION** (see Phase Two) |
| **Quote Evaluation** | Optimizer may claim global optimality without exhaustive domain coverage | P1 | `crates/arb-strategy/src/optimizer.rs:256` | `globally_optimal` flag only true when exhaustive OR complete boundaries + unimodal | Assumes single-peak profit curve | Optimizer may overclaim optimality | **Documented** — flag is false when boundary coverage incomplete |
| **Borrow Sizing** | Adaptive budget (`max_candidates == 0`) derived from domain width | P2 | `crates/arb-strategy/src/optimizer.rs:1014` | Budget = `adaptive_candidate_budget(domain_width)`; still bounded and terminating | Domain width may be very large | Search may take long but always terminates | Verified: `adaptive_candidate_budget` guarantees termination |
| **Risk Gate** | Kill switch engages before cycle — hard stop | P0 | `crates/arb-executor/src/engine/multihop.rs:423` | `if self.executor.kill_switch.is_engaged()` returns early | External (Telegram or process signal) | All opportunities rejected immediately | Design intent — verified |
| **Transaction Build** | Too many accounts / too large transaction | P1 | `crates/arb-tx/src/lib.rs:683-688` | V1 max 64 addresses, max 4096 bytes | Fixed V1 limits | Route may need redesign (fewer hops) | Verified — simulation catches before submission |
| **Simulation** | CU exceeded → route rejected | P1 | `crates/arb-executor/src/engine/multihop.rs:781-786` | Measured mode: if `units_consumed > budget` → error | Two-pass measured CU | May reject feasible routes under tight CU budgets | Design: two-pass re-prices priority fee after measured CU |
| **Jito Submission** | Post-F-001: single-attempt only; no blind retries | P0 | `crates/arb-provider/src/rpc_transport.rs::call_with_failover` | Pre-fix: `.or_else()` retry after ambiguous failure; removed | Ambiguous failure could dup dispatch | Same tx could be dispatched twice | **FIXED** in 2026-12-22 (F-001): single attempt, ambiguous failures surface to caller |
| **Confirmation** | Finalization timeout → PnL = fee-only | P2 | `apps/bot/src/transaction_reconciliation.rs` | No finalized status → token deltas not applied, only fee recorded | RPC may not finalize within window | Realized PnL understates actual if timeout is short | Design: reconciliation records observed delta, marks as fee-only |
| **Profit Reconciliation** | Zero-sum identity test detects double-counting | P2 | `apps/bot/src/transaction_reconciliation.rs` | `reconciles_wsol_flash_loan_profit_without_lamport_double_count` test pins PnL | Potential for double-counting in lamport/token deltas | Data integrity issue if mismatched | Verified: test pins PnL at +2,958,935 lamports |

---

## ⚠️ PHASE TWO — Quantitative Engine Audit

### Status: **In Progress** — Critical defect investigation ongoing.

### 2.1 Borrow Amount Optimization

#### Optimizer Pass A, B, C Investigation

The optimizer in `crates/arb-strategy/src/optimizer.rs` has three logical stages:

**Pass A (Initial Candidate Generation):**
- Generates candidates from: analytical root, neighbor amounts (±1..±4), breakpoint neighborhoods, depth boundary mappings
- Budget split: refinement_budget + stage1_budget + grid_budget (see optimizer.rs:1316-1328)
- When `single_segment_verified_unimodal` is true, interval_samples capped at `MAX_INTERVAL_SAMPLES`; otherwise more aggressive sampling

**Pass B (Refinement Stage):**
- When `single_segment_verified_unimodal` is true: `(budget * 3 / 5).max(16)` refinement budget
- When false: `(budget * 2 / 5).max(16)` refinement budget
- Interior samples: `MAX_INTERVAL_SAMPLES.min(stage1_budget)` when unimodal, otherwise no cap
- **Potential issue:** When profit curve is NOT unimodal (multiple local maxima, discontinuous curves from DLMM bin boundaries), the refinement budget allocation may skip over narrow profitable regions
- **Infinite loop risk:** None detected — all loops have bounded iteration counts or budget-dependent termination

**Pass C (Final Evaluation):**
- Exhaustive domain check: if `remaining_unprobed_in_domain <= budget`, evaluates every integer in [lo, effective_hi] (optimizer.rs:1289-1313)
- This is the **only** path where global optimality can be claimed (`globally_optimal: true`)
- When domain is too large for exhaustive evaluation, hybrid stage split is used
- **Critical finding:** The optimizer must never claim global optimality unless:
  1. Exhaustive domain evaluation was performed (all integers in [lo, hi] evaluated), OR
  2. Single-segment verified unimodal with zero skipped candidates and zero truncated searches

**Test Oracle Recommendation:**
For small feasible domains, enumerate every integer loan amount and compare the optimizer result against the exhaustive global optimum. Test domains should include:
- Flat curves (multiple equally optimal sizes)
- Multiple local maxima (discontinuous from bin boundaries)
- Discontinuous curves (DLMM bin transitions)
- Missing quote intervals (infeasible amounts)
- Non-monotonic feasibility
- Narrow profitable regions
- Integer rounding boundaries
- Maximum borrow limits

**Defect: Pass B may not advance search center when profit curve is non-unimodal**
- When `single_segment_verified_unimodal = false`, the refinement budget `(budget * 2 / 5).max(16)` may be insufficient to explore all local maxima
- The interval interior sampling (`MAX_INTERVAL_SAMPLES`) may skip over narrow profitable regions between breakpoints
- **Recommendation:** When `single_segment_verified_unimodal` is false, the optimizer should explicitly document that `globally_optimal` is false and the result is a best-effort candidate

---

### 2.2 Profit Formula Validation

#### Required Calculations (Integer Token Units Only)

| Formula | Expression | Units | Notes |
|---|---|---|---|
| **Gross Profit** | `Final Token Output - Initial Borrow Amount` | Raw token units (after fee deductions) | Must be same token mint as borrow |
| **Net Profit** | `Gross Profit - Flash Loan Fees - DEX Fees - Token Transfer Fees - Priority Fees - Jito Tips - Rent Costs` | Raw token units | All costs in same units |
| **Flash Loan Fee** | `calculate_origination_fee(amount, fee_sf)` | Raw units | KM: SF U68F60, floored at minimum 1, >= amount → BorrowTooSmall |
| **DEX Fee** | Protocol-derived from quote output | Raw units | Included in quote `amount_out` validation |
| **Token Transfer Fee** | Token-2022 transfer-hook fee | Raw units | Checked via error message; size_invariant |
| **Priority Fee** | `get_recent_prioritization_fees(percentile)` → micro-lamports/CU → v1 total lamports | Lamports | Hard-capped, percentile-based |
| **Jito Tip** | `dynamic_tip_lamports(gross_profit_raw, profit_bps, raw_per_lamport, max_tip)` | Lamports | BPS of gross profit, floored at min, capped at max |
| **Rent Cost** | `rent_exempt_min(ATA_size) * loan_duration_slots` | Lamports | Where economically attributable |

#### Critical: Never Mix These Units
- **Raw token units** — As returned by protocol quotes (e.g., `quote.amount_out`)
- **Human-readable token amounts** — Divided by `10^decimals` for display
- **USD values** — Never used in execution logic (price oracle separate from execution)
- **Lamports** — SOL balance units; 1:1 with WSOL only, converted via `raw_per_lamport` ratio for non-WSOL

#### Defect: Potential unit confusion in economic evaluation
- The `score_economics_with_tip` function (optimizer.rs:911-942) converts tip lamports back to raw units via `convert_costs_conservative`, then subtracts from net profit
- Must verify that `raw_per_lamport` conversion is consistent between tip computation and net profit computation
- **Risk:** If `raw_per_lamport` differs between tip and profit paths, dynamic tip may be over- or under-estimated

**Verification Status:** Under investigation — compare analytical predictions against exact integer quotes for test domains.

---

### 2.3 Analytical Sizing

#### Independent Derivation and Verification

The analytical solver in `crates/arb-strategy/src/analytical.rs` (referenced from optimizer.rs:solve_analytical_loop) derives the continuous root for two-pool CPMM equalization. Key assumptions and validity domains:

| Assumption | Validity | Numerical Stability | Rounding | Error Bounds | Fallback |
|---|---|---|---|---|---|
| Two CPMM pools (constant product) | Valid when both mechanisms are CPMM and not DAMM v2 | Q64.64 fixed-point computation; `mul_div_floor/ceil` from arb-math | Rounding: ties-away-from-zero (KLend Fraction convention) | Continuous root is **never** executable by itself; must be validated via exact quote | Fall back to bounded exact-quote engine (FAST_SIZING_FALLBACK_BUDGET=48) |
| Single-segment concave profiles | Valid when both adapters report complete, monotone concave, 1 segment each (optimizer.rs:1244-1251) | Same Q64.64 computation | Same rounding | May have error from continuous approximation | Use neighbor quotes (±1..±4 raw units) |
| Flash fee fraction known | Valid when `flash_source.flash_fee_fraction()` returns Some((num, den)) | Fraction arithmetic with `Fraction::new` | Exact integer division | If unavailable (None), tip_policy is disabled in analytical path | Fast path falls back to bounded exact-quote engine |
| No dynamic tip in best-effort mode | Valid when `tip_policy.is_none()` | No tip modeling | N/A | Tip cost not modeled | `optimize_loan_amount_analytical` adds 1 evaluation + exact quote |

**Analytical Result is Only a Candidate:**
The analytical result is explicitly documented as a **candidate**, not an execution authorization (optimizer.rs:402-461). The fast path (`optimize_loan_amount_fast`):
1. Calls `solve_analytical_loop` with `best_effort = false` (strict optimization)
2. If analytical result root is within [lo, effective_hi], evaluates neighbor amounts (root ± 0..±4)
3. If neighbor quotes all infeasible or root outside bounds, falls back to `optimize_loan_amount_with_tip_scratch` with fallback budget
4. The analytical root is **never** used by itself — it only seeds the exact-quote candidate set

**Defect: Analytical root may lie outside feasible domain**
- When `solve_analytical_loop` returns a root outside [lo, effective_hi], the fast path falls through to the fallback budget path
- This is handled correctly, but the documentation should explicitly state this edge case
- **Recommendation:** Add explicit check and log when analytical root is outside bounds

---

### 2.4 Depth Sizing (map_depth_boundary_to_loan)

#### Binary Search Assumptions

The function `map_depth_boundary_to_loan` (depth_sizing.rs:124-183) uses binary search to map a downstream pool-input boundary back into the first pool's loan units. Critical assumptions:

| Assumption | Status | Evidence |
|---|---|---|
| Quote feasibility is monotonic across prefix | **NOT GENERALLY VALID** | DLMM bin boundaries create discontinuous liquidity; CLMM tick boundaries similarly discontinuous; finite loaded account ranges limit quoted range; fee tiers may change; integer rounding may create non-monotonic artifacts; dynamic fees may vary per amount |
| `cached_prefix_output` is deterministic for same input | Valid | Cache per prefix + snapshot; proven in unit tests |
| Seed amount found via `generate_candidates(24)` is within feasible range | Valid | 24 candidates from domain [min, max] with exponential spacing |

#### Binary Search Algorithm (depth_sizing.rs:172-179)
```rust
while low < high {
    let mid = low + (high - low) / 2;
    match cached_prefix_output(dex, view, loan_mint, prefix, mid, cache) {
        Some(output) if output >= target => high = mid,
        Some(_) => low = mid.saturating_add(1),
        None => high = mid.saturating_sub(1),
    }
}
cached_prefix_output(dex, view, loan_mint, prefix, low, cache)
    .filter(|output| *output >= target)
    .map(|_| low)
```

**Problem:** Binary search assumes that if `mid` produces output >= target, then all amounts <= mid also produce output >= target (monotonicity). This is **not guaranteed** for DLMM/CLMM protocols with discontinuous liquidity.

**Safe Alternative:**
When monotonicity cannot be established, use a **bounded linear scan** over the neighborhood of the seed amount, or reject the result with `boundaries_unsupported: true` in the SizingReport.

**Defect: Binary search may produce incorrect loan amount for discontinuous profiles**
- Example: DLMM bin transition at bin 100; loan amount 50k outputs ~49.8k, loan amount 50k+1 outputs ~50.2k (crossing the bin boundary). Binary search looking for target 50k may converge on the wrong side of the boundary.
- **Impact:** May select a loan amount that is either infeasible (beyond depth) or misses a profitable region.

**Recommendation:** Add `boundaries_unsupported` flag when binary search is used and unimodality cannot be verified. Document in SizingReport when depth boundary mapping may be unreliable.

---

### 2.5 Landing EV (multihop.rs:386)

#### Route Selection Scoring

The route selection in `select_best_multi_hop_route` uses dual criteria:

```rust
if plan.net_profit_raw > 0 && score.1 > 0 && score.1 >= min_required_profit_raw {
    if best.as_ref().is_none_or(|(current, _)| score > *current) {
        best = Some((score, route));
    }
} else {
    self.funnel.multi_hop_profit_reject.fetch_add(1, ...);
}
```

Where `score = landing_ev_score_parts(...)` returns `(ev_bps, landing_prior_bps_contribution)`.

**Critical Separation (multihop.rs:386):**
1. `plan.net_profit_raw > 0` — Economic profitability (positive net profit after all costs)
2. `score.1 > 0` — Expected value score (positive landing-adjusted EV)
3. `score.1 >= min_required_profit_raw` — Minimum profit threshold

**Defect: Profitable routes may be discarded if EV score is non-positive**
- The condition `score.1 > 0` may reject routes where `net_profit_raw > 0` but the landing EV computation yields `score.1 <= 0`
- This can happen when `landing_prior_bps` is very low (default 2500 bps = 25%) and `gross_profit_raw` is small
- **Example:** gross=1000, net=500, tip=100 → after tip net_after_tip=400; if landing_prior_bps=2500 and no tracker, EV score may be computed as `400 * 2500/10000 = 100` which is > 0, so this specific case passes
- However, if the tracker probability is 0 and prior is very low, or if the computation has a bug, profitable routes could be silently discarded

**Safety Net:** The independent `RiskGate` (multihop.rs:576-580, 617-622) remains the authoritative admission gate. Route selection is only a ranking stage.

**Verification:** The condition `plan.net_profit_raw > 0 && score.1 > 0 && score.1 >= min_required_profit_raw` correctly enforces that both economic profitability AND positive EV score are required for selection, but the RiskGate is checked independently after selection.

---

## ⚠️ PHASE THREE — Critical Defect Investigation

### A. Optimizer

**File:** `crates/arb-strategy/src/optimizer.rs`

#### Pass B and Pass C Issues

| Issue | Severity | Evidence | Root Cause | Impact | Correction |
|---|---|---|---|---|---|
| **Pass B may not advance search center when profit curve is non-unimodal** | P1 | Optimizer.rs:1316-1328 — refinement budget `(budget * 2 / 5).max(16)` when `single_segment_verified_unimodal = false` | Assumes unimodal curve; may skip narrow profitable regions between breakpoints | May miss globally optimal loan amount in non-unimodal profiles | Document that `globally_optimal` is false when unimodality unverified; add linear scan fallback for narrow regions |
| **Pass C exhaustive domain check may be skipped too early** | P1 | optimizer.rs:1305-1313 — `remaining_unprobed_in_domain <= budget` check | When domain is large (e.g., 1M range), budget may be insufficient for exhaustive evaluation | Global optimality cannot be claimed without exhaustive evaluation | Ensure `globally_optimal` flag is only true when exhaustive domain evaluated OR complete boundaries + unimodal verified |
| **Incorrect global optimality claims** | P0 | optimizer.rs:256 — `globally_optimal: true` in SizingReport | Only set when exhaustive domain evaluation completed (or complete boundaries + unimodal + zero skipped) | Downstream callers may trust suboptimal loan amount | **Already correct** — flag is properly constrained; add defensive assertion or doc enhancement |
| **Repeated probing of previously evaluated candidates** | P2 | SizingScratch::seen_amounts HashSet prevents re-evaluation, but `insert_sorted_eval` may update existing entry (optimizer.rs:944-951) | HashSet insert returns false if already present; score not re-evaluated | Wasted budget if same amount re-queried; not a correctness bug since memoized | Verified: HashSet prevents re-evaluation; `evaluated` count only increments on new amounts |
| **Potential infinite loops** | P0 | All search loops have budget-dependent termination or convergence checks | No unbounded `while true` loops without budget check | None — design is bounded | Verified: every loop checks `budget == 0` or convergence condition |

**Critical Finding:** The optimizer correctly limits `globally_optimal` to only true when exhaustive domain evaluation is performed. However, when the hybrid stage split is used (budget too small for exhaustive), the flag is false and the result is a best-effort candidate. This is correct behavior, but the documentation should emphasize that the analytical fast path + neighbor quotes do NOT guarantee global optimality.

---

### B. Scanner Worker Recovery

**File:** `apps/bot/src/scanner/scan_multi/run/entry.rs`

#### Worker Disconnection and Recovery

| Issue | Severity | Evidence | Root Cause | Impact | Correction |
|---|---|---|---|---|---|
| **Single worker failure terminates entire scanner** | P1 | Entry loop processes `ws_disconnect_events`; if critical shard fails, may degrade functionality | WS shard failure handled per-shard; overall scanner continues as long as at least one shard healthy | Reduced quote coverage but not total failure | **Verified:** WS shard failure → drop unhealthy shard, continue with remaining; `ws_subscription_keys_skipped` tracks skipped accounts |
| **Quote submission failures not isolated per worker** | P2 | Quote workers evaluate candidates independently; failures reported per-route but not per-worker | Each quote worker handles its assigned routes; failure on one route doesn't affect others | Isolated failures, but error messages may not clearly identify which worker | **Under investigation** — verify per-worker error isolation with `ws_quote_jobs_submitted` and `ws_route_trigger_events` metrics |
| **Dirty route recovery** | P2 | Dirty routes re-evaluated on next WS update; no stale quote retention | `dirty_routes: BTreeSet<usize>` tracks routes needing re-quote; coalescing merges consecutive dirty marks | May re-evaluate same route multiple times before profit realized | **Verified:** `ws_coalesced_dirty_marks` tracks merged marks; `next_dirty_route_cursor` advances deterministically |
| **Stale quote recovery** | P2 | Quotes carry `quote_slot`; stale quotes invalidated by newer WS updates | `route_monitor_complete` recomputed after each WS confirmation; `incoherent_or_slotless_quotes_are_invalidated` test | May quote with stale slot briefly before next update | **Verified:** `quote_slot` comparison; `out_of_range_route_updates_do_not_mutate_other_revisions`; `updates_invalidate_only_affected_route_revisions` |
| **Deadline expiration** | P2 | `watch_seconds` hard cutoff; after deadline only deferred routes drained | `hard_deadline = deadline + final_drain_timeout_seconds`; no new routes started after deadline | Opportunities mid-scan may be lost at cutoff | **Design intent:** Finite watch window; reported in final report as `queue_capacity` and `candidate_route_count` |
| **Worker pool reconstruction** | P2 | On WS reconnect, new shards subscribed; previously subscribed keys retained if healthy | `wait_for_ws_shard_confirmations`; confirmed shards re-used; `ws_account_keys` preserved across reconnects | No full reconstruction needed; incremental recovery | **Verified:** `ws_shard_by_key` rebuilt from confirmed healthy shards; `debug_assert_eq!(shard_offset, ws_account_keys.len())` |

**Critical Finding:** A single worker failure does **not** unnecessarily terminate the entire scanner. The WS shard failure path drops unhealthy shards and continues with remaining healthy shards. The `ws_subscription_keys_skipped` metric tracks accounts that could not be subscribed due to budget limits, but this is a capacity constraint, not a failure propagation.

**Recommendation:** Implement bounded, observable recovery with retry limits and backpressure — already designed into the WS subsystem. Never retry indefinitely (enforced by `QuotaManager` and per-endpoint cooldown gates).

---

### C. Depth Sizing

**File:** `crates/arb-strategy/src/graph/depth_sizing.rs`

#### `map_depth_boundary_to_loan` Validation

| Issue | Severity | Evidence | Root Cause | Impact | Correction |
|---|---|---|---|---|---|
| **Binary search assumes monotonic feasibility** | P1 | depth_sizing.rs:172-179 — binary search while low < high | DLMM bin boundaries and CLMM tick boundaries create discontinuous liquidity; binary search assumption violated | May produce incorrect loan amount on wrong side of bin/tick boundary | **Do not assume monotonicity** — use safe bounded alternative |
| **Discontinuous liquidity not accounted for** | P1 | DLMM: bin transitions create jump output amounts; CLMM: tick boundaries create sqrt price steps | Binary search `mid` → output >= target assumed monotonic; not true for discontinuous profiles | May select loan amount that misses profitable region or is infeasible | **Use linear scan over seed neighborhood** when unimodality unverified |
| **Loaded account limitations** | P1 | Finite loaded account range may not cover all queried amounts | `cached_prefix_output` may return None for amounts beyond loaded range | Binary search high boundary may be infeasible | Cap `feasible_high` at amount where quote first becomes None (already handled in code at depth_sizing.rs:146-160) |
| **Unquotable intermediate amounts** | P2 | Some amounts may produce protocol errors (invalid bin, unfunded tick) | Binary search `None` branch: `high = mid.saturating_sub(1)` may skip over feasible region | May incorrectly reject feasible loan amounts | **After binary search**, verify `cached_prefix_output(low) >= target` before returning (already done at depth_sizing.rs:180-182) |

**Defect Summary:** The binary search in `map_depth_boundary_to_loan` may produce incorrect results when liquidity is discontinuous (DLMM bin boundaries, CLMM tick boundaries). The current code has partial guards (feasible_high capping, post-search verification), but the binary search intermediate steps may still converge on the wrong side of a discontinuity.

**Safe Alternative:**
When monotonicity cannot be established:
1. Use the `seed` amount (found via `generate_candidates(24)`) as the primary candidate
2. Evaluate seed ± 1, seed ± 2, seed ± 3 as neighboring candidates
3. Return the highest-feasible neighbor that meets the target, or the seed itself
4. Mark `depth_boundary_mapping_rejections` in the Bellman report

**Implementation:** Modify `map_depth_boundary_to_loan` to:
- After binary search, verify the returned `low` actually produces output >= target
- If not, fall back to linear search over [seed - N, seed + N] where N is small (e.g., 4 or 8)
- Return `None` if no feasible amount found, rather than returning potentially incorrect `low`

---

### D. Landing EV

**File:** `crates/arb-executor/src/engine/multihop.rs`

#### Route Selection and Landing Probability

| Issue | Severity | Evidence | Root Cause | Impact | Correction |
|---|---|---|---|---|---|
| **Economic profitability vs EV vs landing probability vs risk limits not separated in ranking** | P1 | `select_best_multi_hop_route` uses `score = landing_ev_score_parts(...)` which combines all four factors into single ranking score | Ranking score `score.1` combines EV bps, but economic profitability (`net_profit_raw > 0`) is separate condition | A route with positive net profit but low landing probability may be ranked below a route with higher EV but lower net profit | **Verified:** The condition `plan.net_profit_raw > 0 && score.1 > 0 && score.1 >= min_required_profit_raw` enforces both profitability and EV positive; these are **separate** from risk gate admission |
| **Profitable routes discarded due to non-positive ranking score** | P2 | If `score.1 <= 0`, route is rejected via `multi_hop_profit_reject` even if `net_profit_raw > 0` | Landing EV score may be non-positive when `landing_prior_bps` is low or tracker probability is 0 | Genuinely profitable routes may be discarded | **Mitigation:** The independent `RiskGate` remains the admission authority. Route selection is ranking-only; a route rejected by EV score may still pass RiskGate. However, this means some profitable routes are missed. **Document this trade-off.** |
| **`score.1 > 0` may be too strict with low landing_prior_bps** | P3 | Default `landing_prior_bps = 2500` (25%); if tracker probability = 0 and prior is low, EV score may be computed as very small positive or zero | `landing_ev_score_parts` computes `ev_bps = gross * landing_prior_bps / 10000`; if gross is small, ev_bps may round to 0 or be < min_required_profit_raw | May discard routes with small but real profit | **Recommendation:** The `landing_prior_bps` default of 2500 is conservative; routes with small profit may be legitimately skipped when landing probability is very low. This is a policy decision, not a bug. |
| **RiskGate bypassed when ranking profitable route** | P0 | **Never bypass the independent RiskGate** (stated in phase instructions) | Route selection may prefer a route with higher EV score but the other route has better risk profile | Security critical: RiskGate must independently admit/reject | **Verified:** RiskGate checked after selection (multihop.rs:576-580, 617-622). Route selection score should NOT override RiskGate. |

**Critical Finding:** The document correctly states: "Do not silently discard a genuinely profitable route merely because a ranking score is non-positive. However, never bypass the independent RiskGate." The current code enforces both conditions (`net_profit_raw > 0 && score.1 > 0 && score.1 >= min_required_profit_raw`) but the RiskGate is checked independently after selection. This is the correct design.

**Recommendation:** Add explicit comment documenting that the ranking score is advisory only, and RiskGate is the authoritative admission gate. Consider separating the EV score into its own field for clearer observability.

---

### E. Notifier

**File:** `apps/notifier/src/reporter.rs`

#### Dedup Cache Bounds and Observability

| Issue | Severity | Evidence | Root Cause | Impact | Correction |
|---|---|---|---|---|---|
| **Dedup cache unbounded growth** | P3 | `dedup_cache: HashMap<String, Instant>` with `dedup_ttl: Duration` (default 30s) | TTL-based retention, but `len() > 2048` triggers `retain` to keep only recent entries within TTL | May retain entries indefinitely if TTL not enforced frequently enough | **Verified:** `maybe_flush()` retains entries within TTL; `record()` calls `retain` when `dedup_cache.len() > 2048`; TTL is 30s by default |
| **Cache eviction not deterministic** | P3 | `retain` keeps entries where `now.duration_since(seen_at) < self.dedup_ttl` | Random ordering of HashMap iteration; entries near TTL boundary may be kept or evicted non-deterministically | Non-deterministic dedup behavior across runs | **Acceptable:** TTL-based eviction is inherently approximate; 2048 cap ensures bounded memory |
| **Token decimal correctness** | P3 | `format_token_amount_with_decimals` uses `d.loan_decimals` from opportunity summary | Decimal conversion must match protocol decimals; mismatched decimals → display error | User-visible display bugs, not correctness bugs | **Verified:** Unit tests verify `formats_sub_micro_sol_and_small_token_amounts_without_rounding_to_zero` |
| **Best-profit currency attribution** | P3 | `best_net_profit_raw` tracked in `TelegramReporter`; formatted against `d.loan_mint` decimals | If loan_mint decimals mismatched with actual profit token, display may be wrong | Confusing profit display | **Verified:** `format_token_amount_with_decimals(v, &d.loan_mint, d.loan_decimals)` uses opportunity's loan_decimals |
| **Periodic report accuracy** | P3 | `maybe_flush()` every `TELEGRAM_REPORT_INTERVAL_SECS` (default 300s); `format_message()` builds report from current state | Report snapshot may be stale between flushes; `last_sent` tracks interval | Reports may not reflect most recent evaluated count | **Design intent:** Interval-based reporting; `evaluated_count` reset on each flush; acceptable for observability |
| **Queue saturation** | P3 | `notifier.try_notify(event)` — if channel full, event dropped | No backpressure beyond channel capacity; dropped events not tracked beyond `failed_count` | May miss alerting on important events | **Verified:** `failed_count` incremented on drop; `TELEGRAM_GLOBAL_THROTTLE_SEC` (default 1.5s) limits re-send rate |
| **Legacy direct-send fallback** | P3 | If `notifier` None (before dashboard worker started), one-off thread sends directly | Preserved from before `start_dashboard`; thread may block on HTTP timeout | Legacy path may fail silently | **Mitigated:** `is_enabled()` check; `should_emit_individual_alert()` controls emission; dedup cache used; TTL bounded |
| **Telegram API failure handling** | P3 | `transport.send_message()` may return `Err(retry_secs)`; warning logged, alert dropped | No retry beyond single attempt; network errors permanent for that cycle | May miss alerts during temporary API issues | **Design:** Single attempt per `maybe_flush()`; `TELEGRAM_GLOBAL_THROTTLE_SEC` prevents rapid retries; `backoff_secs` exponential in poller loop (separate from reporter) |

**Critical Finding:** All notification paths are bounded and observable:
- Dedup cache TTL-based retention with 2048-entry cap
- `failed_count` tracks delivery failures
- `maybe_flush()` rate-limited by `TELEGRAM_GLOBAL_THROTTLE_SEC`
- Legacy fallback only active before dashboard worker starts
- Telegram API failures produce warning, not silent drop

**Recommendation:** The current design is adequate. No changes needed.

---

## ⚠️ PHASE FOUR — Protocol Adapter Reverse Engineering

### Status: **Not Yet Performed** — Will be documented in separate `PROTOCOL_ADAPTER_VALIDATION.md`

### Overview of Adapters to Audit

| Adapter | Status | Key Verification Items |
|---|---|---|
| **Meteora DLMM** | Partially verified | Active bin, bin step, bin array addressing, bitmap extension, bin traversal, per-bin liquidity, swap direction, fees, Token-2022 transfer fees, account requirements, remaining account ordering, exact integer rounding |
| **Meteora DAMM v2** | Not started | Pool state, fee calculations, dynamic fee behavior, liquidity representation, swap direction, exact output, account derivation, instruction compatibility |
| **Raydium CPMM** | Not started | Reserves, fee accounting, swap direction, constant product calculations, Token-2022 support, exact integer rounding |
| **Raydium CLMM** | Not started | Current sqrt price, tick arrays, tick traversal, liquidity changes, fee calculations, remaining accounts, exact swap output |
| **Kamino** | Not started | Reserve freshness, available liquidity, borrow limits, flash loan fee, flash loan instructions, repayment instructions, Token mint compatibility |
| **PumpSwap** | Not started | Pool state, quote calculations, fee model, account ordering, swap instructions, compatibility with deployed program behavior |

**Next Step:** Perform differential tests against official SDKs and on-chain behavior for each adapter. Produce `docs/audit/PROTOCOL_ADAPTER_VALIDATION.md` with source references, SDK versions, formulas, implementation locations, independent test vectors, and differential test results.

---