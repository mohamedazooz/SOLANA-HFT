# SOLANA-HFT — Phase 20: Profit, Sizing, Fee Oracle & Forensic Replay

**Date:** 2026-12-31
**Machine-readable artifacts:** [`candidate_lifecycle_replay.jsonl`](../../artifacts/phase20-reverse-engineering-20261231/candidate_lifecycle_replay.jsonl), [`candidate_rejection_funnel.json`](../../artifacts/phase20-reverse-engineering-20261231/candidate_rejection_funnel.json), [`fee_oracle_trace.json`](../../artifacts/phase20-reverse-engineering-20261231/fee_oracle_trace.json), [`profit_reconstruction.json`](../../artifacts/phase20-reverse-engineering-20261231/profit_reconstruction.json), [`missing_evidence.json`](../../artifacts/phase20-reverse-engineering-20261231/missing_evidence.json).

---

## 1. Exact Profit Formula Verification

Implemented across `crates/arb-strategy/src/graph/evaluation.rs:180-198`, `crates/arb-strategy/src/lib.rs:682-699, 885-907`, and `crates/arb-strategy/src/costs.rs:416-425`:

```text
total_repayment      = principal + kamino_origination_fee(principal)       [raw loan_mint]
gross_edge_raw       = final_amount_out - principal                        [raw loan_mint; DEX/protocol/creator/Token-2022 fees already inside final_amount_out]
gross_profit_raw     = final_amount_out - total_repayment                  [raw loan_mint; Kamino fee ALREADY deducted]
cost_in_loan_raw     = ceil((base_fee + priority_fee + jito_tip) * num / den)  [1:1 for WSOL]
net_profit_raw       = gross_profit_raw - cost_in_loan_raw                 [raw loan_mint]
```

**Verification across Phase 19 artifacts:**
- Fee-complete exact quotes (`costs_complete == true`): **`15 / 44` (34.1%)** (`runA: 1/7`, `runB: 7/19`, `runC: 7/18`).
- Formula mismatches (`net_profit_raw != gross_profit_raw - base_fee - priority_fee - jito_tip`): **`0 / 15`**.
- `kamino_fee_already_in_gross == true` on **`15 / 15`** quotes.
- ATA rent: **Excluded** from route profit (`evaluation.rs:1414-1418`, `pricing.rs:88-93`).
- `jito_tip_lamports`: **`0`** in all 44 Phase 19 quotes (`jito_bundle_effective` returns `false` in shadow mode, `pricing.rs:2553-2572`).
- `base_fee_lamports`: **`5,000`** in all 44 Phase 19 quotes.

### Critical Comparison Correction (`best_gross` vs `best_net`)
Phase 19's summary compared **unrelated candidates across different runs and fee-completeness states**:

| Run | Best Gross Candidate | Route ID / DEX | Loan (lamports) | Gross (lamports) | Fee Complete? | Best Fee-Complete Net Candidate | Route ID / DEX | Loan | Gross | Priority Fee | Net (lamports) | Same Candidate? |
|---|---|---|---:|---:|---|---|---|---:|---:|---:|---:|---|
| `runA-curated` | `r_ec730d30...` | `CLMM → CLMM` | 1,000,000 | **-164** | **No** (miss) | `r_9e24b016...` | `CLMM → DLMM` | 1,000,000 | -684,458 | 25,000 | **-714,458** | **No** |
| `runB-targeted` | `r_cd9f8970...` | `CLMM → CLMM` | 1,000,000 | **-284** | **No** (miss) | `r_9265b6da...` | `DLMM → CLMM` | 1,000,000 | -292 | 100,000 | **-105,292** | **No** |
| `runC-targeted` | `r_cd9f8970...` | `CLMM → CLMM` | 1,000,000 | **-287** | **No** (miss) | `r_ebe7b127...` | `CLMM → DAMM-V2` | 1,000,000 | -6,423 | 25,000 | **-36,423** | **No** |

*(In `runC`, `r_9265b6da...` `DLMM → CLMM` had `gross = -292` and `net = -105,292` fee-complete, because its priority fee hit the `100,000` cap while `r_ebe7b127...` paid the `25,000` floor.)*

---

## 2. Why `40 / 44` (90.9%) Phase 19 Exact Quotes Are at `1,000,000` Lamports (0.001 SOL)

1. `.env:157` sets `MIN_LOAN_AMOUNT=1000000` (code default is `2`, `arb-config/src/lib.rs:40`).
2. On unprofitable/concave routes where marginal return ≤ `1 + f_fl`, profit decreases monotonically with loan size, so the analytical optimizer returns the left endpoint `lo = 1_000_000`.
3. `tip_convergence.rs:220-227` **silently clamps `SCAN_MAX_LOAN_SIZE_EVALUATIONS=2048` down to `FAST_SIZING_FALLBACK_BUDGET=48`** (`36` coarse grid points across `[1_000_000, 3_000_000_000]`) and fast path (`195-218`) probes only `9` integers (`root ± 0..4`), **returning early even when `continuous_model_maximum_proven == false`**.
4. `.env:687` sets `MAX_PRICE_IMPACT_BPS=50` (0.50%, vs default `1000` / `.env.example` `100`). Example from `runA-curated` SOL/USDC: `evaluated 36, infeasible 36, impact_rejected 36; first failure: loan 1000000: impacts_bps=[Some(243), Some(79)] limit_bps=50`.
5. **Recorder masking:** `entry.rs:2896-2910` reads `"optimal_loan_raw"` (missing; actual key is `"optimal_loan_amount_raw"`, `evaluation.rs:2258`) and falls back to `"loan_amount_raw"`, so every unprofitable quote records `candidate_input_raw == optimized_loan_raw == 1_000_000`.

---

## 3. Fee Oracle Root-Cause Analysis

- **Why `25 / 44` (56.8%) exact quotes are still cold misses:** `evaluation.rs:1201-1206` calls `canonical_fee_writable_keys()` → `register_active_route_fee_keys()` **inside `evaluate_candidate_inner`**, so the *first* exact quote of every route is guaranteed to miss cache.
- **Why `pf = 25,000` appears even on `costs_complete == true` quotes:** `convert_cu_price_micro_lamports_with_cap` (`pricing.rs:1125-1129`) returns `(flat, "flat_fallback", Some(rate), budget_capped)` whenever `unbounded_lamports <= V1_PRIORITY_FALLBACK_LAMPORTS` (`25,000`). Because `sample_count > 0` and `source` is fresh, `costs_complete` stays `true` while charging a **25,000 lamport minimum floor**. Combined with `base_fee = 5,000`, every `0.001 SOL` quote pays a **3.0%–10.5% fixed-fee hurdle**.
- **Phase 19 Fee Oracle metrics:**

| Metric | `runA-curated` | `runB-targeted` | `runC-targeted` | Total |
|---|---:|---:|---:|---:|
| Cache hits / misses / expired | `8 / 17 / 4` | `18 / 30 / 12` | `14 / 29 / 5` | **`40 / 76 / 21`** |
| Registered active key sets | 17 | 25 | 25 | 67 |
| Prewarm completed / failed | `50 / 35` | `203 / 12` | `332 / 0` | `585 / 47` |
| Cooldown skips | 110 | 63 | 50 | 223 |
| EQ fee-complete / incomplete | `1 / 6` | `7 / 12` | `7 / 11` | **`15 / 29`** |
| Incomplete breakdown | `miss: 6` | `miss: 9, exp: 3` | `miss: 10, exp: 1` | `miss: 25, exp: 4` |

- **Kamino flash fee:** `active_reserves=8` (`5` positive fee, `3` zero fee, `0` sentinel/over-100%); `filter_pareto_reserves_per_mint` collapsed all 8 to **1** WSOL reserve (`093c7a30a890`). Observed `kamino_fee_raw = 10` on `1,000,000` (`0.001%`), `92` on `9,242,383`.

---

## 4. Phase 19 Candidate-Level Rejection Funnel & Lifecycle Replay

| Stage | `runA-curated` | `runB-targeted` | `runC-targeted` | Total (A+B+C) |
|---|---:|---:|---:|---:|
| Discovered pools (local targeted JSON) | 10,664 | 10,664 | 10,664 | — |
| Hygiene kept pools (1,406 dropped) | 9,258 | 9,258 | 9,258 | — |
| Monitored pools | 140 | 9,258 | 9,258 | — |
| Unique pools reaching `spot_screen` | 38 | 270 | 270 | — |
| Raw DFS routes (`limit_reached=true`) | 88 | 265 | 265 | 618 |
| Spot screen rejected (`negative_spread`) | 44 | 122 | 131 | 297 |
| Candidate routes scheduled (`2h / 3h`) | 44 (`42/2`) | 143 (`136/7`) | 134 (`127/7`) | 321 |
| Unique routes enqueued in JSONL | 43 | 122 | 123 | 288 |
| Unique routes dispatched | 21 | 47 | 41 | 109 |
| **Unique routes NEVER dispatched** | **22 (51.2%)** | **75 (61.5%)** | **82 (66.7%)** | **179 (62.2%)** |
| `opportunity_id` overlap `disp & eq` | **0 / 7** | **0 / 19** | **0 / 18** | **0 / 44** |
| `exact_quote_completed` | 7 | 19 | 18 | **44** |
| `exact_quote_rejected` | 12 | 53 | 38 | **103** |
| `opportunity_expired` (`missing_account`) | 5 (`3`) | 39 (`26`) | 44 (`42`) | **88 (`71`)** |
| Gross-positive / Net-positive | `0 / 0` | `0 / 0` | `0 / 0` | **`0 / 0`** |

*(Recorded `exact_output_raw` is missing on **44 / 44** Phase 19 events and **105 / 105** Phase 18 events because `entry.rs:2912` queries `"amount_out_raw"` instead of `"output_raw"`.)*
