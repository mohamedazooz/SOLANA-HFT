# SOLANA-HFT — Phase 7 Report: Profitable Arbitrage Opportunity Discovery & Validation

**Date:** 2026-12-30
**Branch / HEAD:** `feat/phase4-phase5-20261230` @ `a23ecd78503c9881d85b6804f0169dd82d8af523` (Phase 5+6+Account-Integrity uncommitted work preserved intact; no commit/push/reset)
**Mode:** Discovery & Validation only — `APP_MODE=shadow`, `SCAN_SIMULATE=0`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`; mainnet read-only + WS; zero signing/simulation/submission.
**Artifacts:** [`artifacts/phase7-opportunity-discovery-20261230/`](../../artifacts/phase7-opportunity-discovery-20261230) (funnel extracts, 3 run reports+logs, test/clippy/fmt/build logs; secret scan 0 hits)

---

## §A Executive Summary

- **Gross Positive discovered? NO.** Across Phase 7 Runs A/B/C (and `route_reevaluated` stdout events), best gross = **−196 lamports**; 0 gross-positive candidates. Same result as Phases 4, 5, 6.
- **Net Positive? NO.** 0 net-positive; no evaluation reached `costs_complete=true` at the comparable 400ms fee budget (probe 0/15; `fee_incomplete` = all exact completions).
- **Revalidation?** Not applicable — no gross-positive candidate existed to revalidate. (Existing machinery: WS re-dirty → NearProfit-tier re-evaluation; gross>0 triggers sync fee refresh + re-sizing in `evaluation.rs`.)
- **Transaction structure built?** Not applicable — no candidate to build for. Offline builder validation exists in `arb-tx` tests (green), but building for a specific route requires a gross-positive route; none was fabricated.
- **Believable opportunity exists? NO.** No opportunity is claimed. **Acceptance Level 1 is NOT reached** (precise blocker in §L).

The one code change this phase is additive and proven by unit tests: **spot-edge ranking of `Pass` routes** (`spot_filter.rs`). Everything else audited (sizer, marginal filter, fee engine, adapters, route graph) was found already sound or already implemented in earlier phases and was documented rather than rewritten.

## §B Root Cause Analysis — where opportunities are lost (measured)

Funnel from Phase 7 runs (A curated / B targeted / C targeted-repeat; 120s+45s each) cross-checked against Phase 4–6 and Account-Integrity reports:

| Stage | In | Out | Rejected / lost | Primary reasons (measured) | Bug or correct? |
|---|---:|---:|---:|---|---|
| Pool discovery | 10,664 pools (inventory) | 10,664 | — | — | Correct |
| Stage-0 Token-2022 hygiene | 10,664 pools / 7,899 mints | 9,258 eligible | 1,406 pools | Unsafe/unsupported extensions (P5 policy) | Correct (safety) |
| Route construction (WSOL cycles) | 9,258 eligible pools | 80 (curated) / 257 (targeted) routes | most pools form no profitable-shaped cycle under caps | `max_cycles_per_reserve`, candidate caps, graph topology | Partly binding: **3-hop cycles almost never constructed** (0/1/2 of 49/139/142 candidates) |
| Spot pre-screen | 80 / 257 routes | 49 / 138–141 Pass | 31 / 115–118 RejectNegativeSpread, 0–1 Unknown | Marginal product ≤ 1+flash−10bps (upper-bound rates) | Correct-direction (proven upper bound; DLMM/CL widened) |
| Snapshot + harvest | dispatched 36–82 jobs/run | accepted 3 / 4 / 10 | stale_discarded 52/16/132 (80–95%), snapshot_rejected 0/1/6 | Revision churn during 8–18s executions; coherent-slot refetches | **Dominant loss mechanism** — latency physics, not a correctness bug |
| Exact quote + sizing | accepted 3/4/10 | exact completed 3/3/4 | quote_rejected final routes 0/0/3; `no_positive_size_after_modeled_costs` 1/1/1 | Price-impact limit at all 36 evaluated sizes; marginal-spread; missing coherent accounts | Correct fail-closed |
| Gross profit | 3/3/4 exact | **0 positive** | best −196 lamports (stdout event, Run B) | Marginal product ≈ par − DEX/flash fees in accepted samples | Market fact in sampled windows |
| Fees | 15 probes + all exact | 0 complete | 15/15 `provider_unavailable` at 400ms | Fee RTT ~700–1,000ms > budget (P6 Run D proved 2/5 complete at 1500ms, non-comparable) | External latency |
| Net profit | — | **0** | — | No gross edge to subtract from | — |

**Unified rejection taxonomy (as emitted today):** `awaiting_exact_quote` (never evaluated in window: 48/138/138 final routes), `stale_discarded`, `snapshot_missing_account`, `snapshot_rejected` (certification), `marginal_spread`, `price_impact_limit_exceeded`, `insufficient_liquidity`, `no_positive_size_after_modeled_costs` (= `NO_GROSS_EDGE` after sizing), `fee_incomplete` (= `FEE_DATA_INCOMPLETE`), `quote_rejected` (adapter/decode), `cancelled` (revision), `queue_expired` (0 observed). No candidate is dropped silently: every final route state is in `final_unique_route_status_counts` and lifecycle invariants hold (`duplicate_completion_detected=0`, `invalid_transition_detected=0` in prior-phase accountings; Phase 7 harvests reconcile `harvested = stale + accepted`).

**Why zero across P4–P7 (evidence-ranked):**
1. **Accepted-sample starvation:** only 1–13 exact completions per run survive harvest; 80–95% of worker results are stale-discarded because execution takes 8–18s (multi-provider snapshot waves + drift retries) while revisions churn every slot. The surviving sample is biased toward quiet pools — exactly where divergence is least likely.
2. **No edge in surviving samples:** best gross −196 lamports at minimum loan (1,000,000) ≈ pure fee drag; spot products of evaluated routes sit at par. Windows sampled contained no constructed 2-hop divergence that survived to harvest.
3. **3-hop surface unexplored:** construction yields 0–2 three-hop candidates (vs 49–140 two-hop), so triangular opportunities were effectively untested in all phases.
4. **Fee budget vs RTT** blocks Net classification (not Gross discovery).

**Fixed this phase:** `Pass`-route dispatch order was construction order; now best marginal edge first (`sort_passed_by_edge_desc`, exact U512 rational product, ordering-only). **Not fixed (external):** provider RTT/revision churn; **documented, not rewritten:** sizer, marginal filter, fee engine (below).

## §C Market Coverage

Stage-0 (identical in P5/P6/AI/P7 windows): discovered 10,664 pools; mints checked 7,899; Token-2022 classified 3,210; rejected-by-extension 1,406 (Raydium-CLMM 1,007 / Meteora-DLMM 274 / DAMM-V2 63 / Raydium-CPMM 62); eligible 9,258. Monitored: 140 curated / 9,258 targeted. Target markets: SOL/USDC, SOL/USDT, JUP/SOL, WBTC/SOL, ZEC/SOL evaluated in curated funnel; WSOL/PUMP (11), ANT/USDC (7), NVDAx/SOL (5) rejected Stage-0 by design (unallowlisted TransferHook `program_id=0, authority≠0`; PermanentDelegate/confidential). Hydration quality in P7: 264/265 candidate pools hydrated, Unknown verdicts ≈0 — pool-data coverage is not the constraint; harvest survival is.

## §D Route Coverage

| Run | Candidates | 2-hop | 3-hop | Exact-evaluated final routes | Awaiting at end |
|---|---:|---:|---:|---:|---:|
| A curated | 49 | 49 | 0 | 1 | 48 |
| B targeted | 139 | 138 | 1 | 1 | 138 |
| C targeted | 142 | 140 | 2 | 4 | 138 |

Route graph rules verified in code (`candidates.rs`, `arb-strategy::graph`): directed edges only from real adapters, WSOL-closed cycles only, both orders evaluated for 2-pool pairs, duplicate-pool cycles excluded by construction. Binding constraint is cycle-construction breadth (per-reserve cycle budget / graph search), not duplicate handling.

## §E Quote Accuracy (differential evidence)

No new external-SDK differential harness was built this phase (existing coverage was audited instead — stated honestly rather than claimed): deterministic fixture/unit tests in-tree — `arb-meteora-dlmm` 18, `arb-damm-v2` 53, `arb-raydium` 92, `arb-raydium-amm-v4` 6, `arb-raydium-stable` 5, `arb-kamino-klend` 9, `arb-strategy` 212, `arb-tx` 48, `arb-pool-filter` 55, bot scan_multi 288 `#[test]`s; Account-Integrity reference audit (prior phase, accepted baseline): 143/143 accounts valid, 30/30 slot-aware cross-provider matches. DLMM bin-array traversal, CLMM tick walks, dynamic fees, and Token-2022 transfer-fee handling are exercised by those suites; workspace gates are green (§14). **Gap:** no same-slot ⇄ official-SDK quote diff was run in Phase 7; quote-math changes were not made, so no new divergence risk was introduced.

## §F Optimal Sizing

Audited, already implemented to Phase 7-F standard — **not rewritten**: `arb-strategy` analytical solver (closed-form/stepper per curve segment) → exact quote at root ± neighbors (≤9) → golden-section refinement → bounded exact search fallback (48) with depth-boundary neighborhoods (`optimize_loan_amount_fast`, `optimizer.rs`). Evaluation reports method `proven_analytical_seed_plus_depth_aware_bounded_exact_quote_search_with_full_remaining_golden_refinement`, evaluated sizes, infeasible/impact-rejected counts, and liquidity caps. No fixed borrow amount; minimum loan 1,000,000 lamports is a configured bound, and observed optima sit at/near it because edge (when any) is only marginal at zero size — sizing is not hiding profitable sizes in accepted samples (36-size evaluations included impact-rejected ladders). Tests: interior/boundary/non-smooth cases exist in `optimizer.rs`/`analytical.rs` suites (212 tests green).

## §G Fee Breakdown

Waterfall per candidate (unchanged, audited in `pricing.rs`/`evaluation.rs`): DEX fees inside exact quotes (incl. dynamic DLMM/CLMM fees and Token-2022 transfer fees where adapter-modeled — never double-counted externally) → gross → Kamino flash fee from live reserve config (`on_chain_reserve` source in all P6 samples) → base fee 5,000 lamports/signature → priority fee (live Helius estimate / `getRecentPrioritizationFees`, ceiling CU conversion; Phase 6 separated sync pool + class cooldowns) → Jito tip `not_applicable` when bundling disabled → net. ATA rent is **not** deducted as recurring cost (`ata_rent_deducted_from_route_profit=false` in samples); one-time ATA creation is not modeled in shadow quotes because no transaction is built — flagged as a Level-4 prerequisite, not silently assumed zero for execution. `costs_complete=false` ⇒ `net_profit_raw=null`, status `UNKNOWN`-equivalent (`fee_incomplete`), never Net Positive.

## §H Profitability — best candidates (all shown, positives and negatives)

Phase 7 stdout `route_reevaluated` gross values (lamports):

| Rank | Run | Gross (lamports) | Note |
|---:|---|---:|---|
| 1 | B | **−196** | best observed; ≈ fee drag at min loan |
| 2 | B | −1,107 | also report-final best for B |
| 3 | C | −3,709 | |
| 4 | A | −4,457 | report-final best for A |
| 5 | B | −10,109 | |
| 6 | A | −17,201 | |
| 7 | C | −57,894 | |
| 8 | C | −156,236 | ×2 events |
| 9 | A | −698,290 | |

Report-final states: A 1 route `no_positive_size_after_modeled_costs`; B 1 same; C 1 same + 3 `quote_rejected`. Prior phases' best were similar (−295 P6-B, −367 P5-C). **No gross-positive candidate exists to waterfall.** Every candidate shown is negative; none was reclassified.

## §I Revalidation

Not triggered (no gross-positive). Existing paths that *would* revalidate: WS re-dirty → NearProfit tier (previous net ≥0) fresh snapshot → certification gate → exact quote → re-size → sync fee refresh. Stale results are discarded at harvest by revision equality — a quote is never reused across revisions.

## §J Execution Build Validation

Not reachable without a gross-positive route (Level 4 requires Level 1–3 first). Offline builder machinery exists and is tested (`arb-tx`: instruction ordering, borrow→swaps→repay composition, meta ordering, size/account limits, v1 sealing — suites green). No transaction was built for a fabricated route, and none was signed or sent. Honest gap: end-to-end build for a *live candidate route* remains unexercised until a gross-positive appears.

## §K Safety

Every Phase 7 run forced (process env): `APP_MODE=shadow`, `CONFIG_PROFILE=shadow`, `ENABLE_LIVE_SUBMIT=false`, `SIGNER_BACKEND=disabled`, `SOLANA_CLUSTER=mainnet-beta`, `SCAN_SIMULATE=0`, 4 workers, sync fee timeout at 400ms default. Verified in `shadow-run-metadata.json` process_config per run. No signing, wallet access, simulation, or submission occurred; logs scrubbed to host labels (secret scan 0 hits over all artifacts).

## §L Git State & Acceptance Levels

- Branch `feat/phase4-phase5-20261230` @ `a23ecd7`; Phase 5, Phase 6, and Account-Integrity uncommitted changes preserved untouched (12 files + untracked integrity/phase6 artifacts at start). Phase-7-only tracked change: `apps/bot/src/scanner/scan_multi/spot_filter.rs` (+edge ranking & test). New: this report + `artifacts/phase7-opportunity-discovery-20261230/`. No commit, no push, no reset/clean.
- **Level 1 (closed route + exact quote + gross-positive): NOT reached** — routes closed and exact-quoted successfully, gross-positive absent in all accepted samples across P4–P7.
- Levels 2–4: not reached (depend on Level 1). Machinery for each is implemented/tested offline; Level 2's fee completion was proven attainable in P6's labeled diagnostic (2/5 probes at 1500ms), not in comparable windows.

### Quality gates (Phase 7)
`cargo fmt --all -- --check` PASS · `cargo clippy --workspace --all-targets -- -D warnings` PASS · `cargo test --workspace --quiet` **1,550 passed, 0 failed, 2 ignored** · `cargo build --release -p bot --bin scan_multi` PASS. New test: `phase7_pass_routes_are_ranked_by_marginal_edge_desc` (edge scale par/+5%, admission unchanged, order-independent ranking).

### What would have to change to reach Level 1 next (evidence-based, not implemented blindly)
1. **Harvest survival:** cut evaluation latency (snapshot waves are the cost; 8–18s/job) or accept-on-fresh-snapshot semantics that don't require revision-quiet pools — e.g. evaluate from the certified WS store view without a fresh HTTP snapshot when certification passes. This is the single largest measured lever (80–95% stale loss).
2. **3-hop construction breadth:** raise per-reserve cycle construction so triangular routes exist in candidate sets at all (currently 0–2).
3. **Provider RTT recovery / staked QoS** for fee completion at ≤400ms.
4. Re-run identical protocol; only a surviving gross-positive triggers revalidation → fee completion → offline build validation.

**No opportunity is claimed. Simulation remains unjustified; mainnet remains not ready.**
